// 发布版用 GUI 子系统：安装后从快捷方式启动不再弹出控制台窗口。
// 调试构建仍保留控制台，方便 --log 之外的实时输出。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod covers;
mod db;
mod library;
mod metadata;
mod net;
mod online;
mod queue;
mod resample;
mod shell;
mod tagwrite;

use crossbeam_channel::{Receiver, Sender, TryRecvError};
use db::Db;
use slint::{Model, ModelRc, Rgba8Pixel, RenderingState, SharedPixelBuffer, Timer, TimerMode, VecModel};
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

slint::include_modules!();

static START: OnceLock<Instant> = OnceLock::new();
static LOG_FILE: OnceLock<Mutex<std::fs::File>> = OnceLock::new();
/// 底部轻提示的序号：新提示覆盖旧提示时，旧定时器不再把它关掉
static TOAST_GEN: AtomicU64 = AtomicU64::new(0);

pub fn now_ms() -> f64 {
    START.get().map(|t| t.elapsed().as_secs_f64() * 1000.0).unwrap_or(0.0)
}

/// 列表一屏外预留的缓冲行数（滚动时提前备好，滚出即回收）
const BUFFER_ROWS: usize = 6;
/// 单行高度，必须与 ui/app.slint 里 view.cell-h 一致
const CELL_H: f32 = 56.0;
/// 专辑 / 艺人页是双列卡片行，行高与歌曲行不同，需与 UI 的 card cell-h 一致
const CARD_CELL_H: f32 = 76.0;

fn route_cell_h(route: i32) -> f32 {
    if route == 1 || route == 2 {
        CARD_CELL_H
    } else {
        CELL_H
    }
}

/// 专辑 / 艺人页是双列卡片，窗口起点必须落在偶数列上，否则卡片会错位
fn route_cols(route: i32) -> usize {
    if route == 1 || route == 2 {
        2
    } else {
        1
    }
}
/// 行窗口大小：按可见 11 行 + 两侧缓冲估算，与页面实际高度无关，
/// 这样纹理驻留张数有固定上界（23 × 72px × 4 ≈ 0.5MB）。
const LIST_WIN_ROWS: usize = 11 + 2 * BUFFER_ROWS;
/// 搜索结果最多取这么多条（滚动条与播放队列都基于它）
const SEARCH_LIMIT: usize = 500;
/// 黑胶转速（度/秒）：18°/s ≈ 20 秒一圈。唱片图标尺寸小，按 33⅓ rpm 的 200°/s 转太快，人眼看着不对，
/// 因此保留慢速视觉档（不按物理真实值）
const VINYL_DEG_PER_SEC: f32 = 18.0;

/// 列表里一行指向的对象
#[derive(Clone, PartialEq)]
enum Sel {
    Track(i64),
    Album(String, String),
    Artist(String),
    Playlist(i64),
}

/// 一行的展示数据 + 点击后要做什么
#[derive(Clone, PartialEq)]
struct RowData {
    sel: Sel,
    title: String,
    sub: String,
    album: String,
    duration: f64,
    cover: Option<u64>,
    is_fav: bool,
    /// 标签页列：标签格式与文件修改时间（其它页为空）
    tag_format: String,
    mtime_text: String,
}

/// 一份行窗口：模型只装当前窗口内的行，start 是窗口第一个元素的绝对下标
struct ListView {
    model: Rc<VecModel<RowItem>>,
    start: usize,
    rows: Vec<RowData>,
    /// 与 rows 同长：该下标是否已把真实内容写进模型（窗口搬移时先只写可见行）
    filled: Vec<bool>,
    /// 待补齐行的下标栈（窗口搬移时把缓冲行排进来，按 tick 限额补齐）
    defer_order: Vec<usize>,
    total: usize,
    mode: i32,
    /// 该列表当前排序（见 db::track_order_by）
    sort: i32,
    /// 该列表排序方向：true = 倒序
    desc: bool,
    /// 该列表的播放队列（歌曲类页面才有）
    all_ids: Vec<i64>,
    /// 整表数据（歌单/详情这类小列表直接缓存在这里）
    cache: Vec<RowData>,
    from_cache: bool,
}

impl ListView {
    fn new(model: Rc<VecModel<RowItem>>) -> Self {
        Self {
            model,
            start: usize::MAX,
            rows: Vec::new(),
            filled: Vec::new(),
            defer_order: Vec::new(),
            total: 0,
            mode: 0,
            sort: 0,
            desc: false,
            all_ids: Vec::new(),
            cache: Vec::new(),
            from_cache: false,
        }
    }

    fn reset(&mut self, mode: i32, total: usize, all_ids: Vec<i64>, cache: Vec<RowData>) {
        self.mode = mode;
        self.total = total;
        self.all_ids = all_ids;
        self.from_cache = !cache.is_empty() || mode == 3;
        self.cache = cache;
        self.start = usize::MAX;
        self.rows.clear();
        self.filled.clear();
        self.defer_order.clear();
        self.model.clear();
    }
}

/// 切页落点前预取的路由数据：落点帧只做元素更新，不再查库
struct StagedRoute {
    route: i32,
    mode: i32,
    total: usize,
    all_ids: Vec<i64>,
    cache: Vec<RowData>,
    start: usize,
    rows: Vec<RowData>,
}

/// 标签页「标签格式」列：容器后缀 + 该容器常见的标签方案（FLAC · Vorbis 等）
fn tag_format_label(path: &str) -> String {
    let ext = std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_uppercase();
    let scheme = match ext.as_str() {
        "FLAC" => "Vorbis",
        "MP3" => "ID3v2",
        "M4A" | "MP4" | "AAC" => "MP4",
        "OGG" | "OPUS" => "Vorbis",
        "WAV" => "RIFF",
        "AIFF" | "AIF" => "ID3v2",
        "APE" => "APE",
        "WMA" => "ASF",
        _ => "",
    };
    match (ext.is_empty(), scheme.is_empty()) {
        (true, _) => "—".to_string(),
        (false, true) => ext,
        (false, false) => format!("{ext} · {scheme}"),
    }
}

fn track_to_row(t: db::TrackRow, fav: &std::collections::HashSet<i64>) -> RowData {
    let is_fav = fav.contains(&t.id);
    RowData {
        sel: Sel::Track(t.id),
        title: t.title,
        sub: t.artist,
        album: t.album,
        duration: t.duration,
        cover: t.cover,
        is_fav,
        tag_format: tag_format_label(&t.path),
        mtime_text: t.mtime_text,
    }
}

fn album_to_row(a: db::AlbumRow) -> RowData {
    let sub = if a.year > 0 {
        format!("{} 首 · {}", a.count, a.year)
    } else {
        format!("{} 首", a.count)
    };
    RowData {
        sel: Sel::Album(a.album.clone(), a.artist.clone()),
        title: a.album,
        sub,
        album: String::new(),
        duration: 0.0,
        cover: a.cover,
        is_fav: false,
        tag_format: String::new(),
        mtime_text: String::new(),
    }
}

fn artist_to_row(a: db::ArtistRow) -> RowData {
    RowData {
        sel: Sel::Artist(a.artist.clone()),
        title: a.artist,
        sub: format!("{} 张专辑 · {} 首", a.albums, a.tracks),
        album: String::new(),
        duration: 0.0,
        cover: a.cover,
        is_fav: false,
        tag_format: String::new(),
        mtime_text: String::new(),
    }
}

fn playlist_to_row(p: db::PlaylistRow) -> RowData {
    RowData {
        sel: Sel::Playlist(p.id),
        title: p.name,
        sub: format!("{} 首", p.count),
        album: String::new(),
        duration: 0.0,
        cover: None,
        is_fav: false,
        tag_format: String::new(),
        mtime_text: String::new(),
    }
}

/// 行数据 → Slint 行（顺带把封面从缓存取出来或排队解码）
fn row_item(
    r: &RowData,
    current: Option<i64>,
    covers: &covers::CoverCache,
    selected: &std::collections::HashSet<i64>,
) -> RowItem {
    let is_current = matches!(r.sel, Sel::Track(id) if Some(id) == current);
    let is_selected = matches!(r.sel, Sel::Track(id) if selected.contains(&id));
    let cover = match r.cover {
        Some(h) => {
            let got = covers.get(h, covers::LIST_PX);
            if got.is_none() {
                covers.request(h, covers::LIST_PX);
            }
            got
        }
        None => None,
    };
    let (artist_parts, artist_seps) = if matches!(r.sel, Sel::Track(_)) {
        let (p, s) = db::split_artist_display(&r.sub);
        (
            ModelRc::new(VecModel::from(
                p.into_iter().map(slint::SharedString::from).collect::<Vec<_>>(),
            )),
            ModelRc::new(VecModel::from(
                s.into_iter().map(slint::SharedString::from).collect::<Vec<_>>(),
            )),
        )
    } else {
        (ModelRc::default(), ModelRc::default())
    };
    RowItem {
        title: r.title.clone().into(),
        sub: r.sub.clone().into(),
        album: r.album.clone().into(),
        duration_text: fmt_time(r.duration).into(),
        cover: cover.map(slint::Image::from_rgba8).unwrap_or_default(),
        has_cover: r.cover.is_some(),
        is_current,
        is_fav: r.is_fav,
        is_selected,
        artist_parts,
        artist_seps,
        tag_format: r.tag_format.clone().into(),
        mtime_text: r.mtime_text.clone().into(),
    }
}

pub fn dlog(msg: &str) {
    let ms = START
        .get()
        .map(|t| t.elapsed().as_secs_f64() * 1000.0)
        .unwrap_or(0.0);
    let line = format!("[{ms:9.1}ms] {msg}");
    use std::io::Write;
    // GUI 子系统下没有控制台，stdout 写入会失败；这里忽略错误，日志仍照常落到 --log 指定的文件
    let mut out = std::io::stdout();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
    if let Some(f) = LOG_FILE.get() {
        if let Ok(mut f) = f.lock() {
            let _ = writeln!(f, "{line}");
            let _ = f.flush();
        }
    }
}

// ---------------- 帧统计 ----------------

struct FrameStats {
    last: Option<Instant>,
    intervals: Vec<f32>,
    /// 超过 25ms 的帧：(累计毫秒, 间隔毫秒)，用于定位卡顿发生在哪一帧
    slow: Vec<(f32, f32)>,
    acc: f32,
    first_done: bool,
    /// 单帧渲染耗时（BeforeRendering → AfterRendering）
    before: Option<Instant>,
    render_ms: Vec<f32>,
}

impl FrameStats {
    fn new() -> Self {
        Self {
            last: None,
            intervals: Vec::with_capacity(8192),
            slow: Vec::new(),
            acc: 0.0,
            first_done: false,
            before: None,
            render_ms: Vec::with_capacity(8192),
        }
    }

    fn begin(&mut self) {
        self.before = Some(Instant::now());
    }

    /// 记录本帧渲染耗时，返回 true 表示首次渲染完成
    fn end(&mut self) -> bool {
        if let Some(t) = self.before.take() {
            let ms = t.elapsed().as_secs_f32() * 1000.0;
            self.render_ms.push(ms);
            if self.render_ms.len() > 8192 {
                self.render_ms.drain(0..4096);
            }
        }
        self.tick()
    }

    /// 只统计连续渲染段（间隔 <60ms，排除空闲），返回 p99 帧间隔
    fn active_p99_since(&self, from: usize) -> f32 {
        let slice = &self.intervals[from.min(self.intervals.len())..];
        let mut v: Vec<f32> = slice.iter().copied().filter(|&d| d < 60.0).collect();
        if v.is_empty() {
            return 0.0;
        }
        v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        v[(((v.len() as f32) * 0.99) as usize).min(v.len() - 1)]
    }

    /// (前 1% 最慢的渲染耗时均值 ms, 最大 ms)
    fn render_stats_since(&self, from: usize) -> (f32, f32) {
        let slice = &self.render_ms[from.min(self.render_ms.len())..];
        if slice.is_empty() {
            return (0.0, 0.0);
        }
        let mut sorted: Vec<f32> = slice.to_vec();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let idx = (((sorted.len() as f32) * 0.99) as usize).min(sorted.len() - 1);
        let max = *sorted.last().unwrap_or(&0.0);
        (sorted[idx], max)
    }

    /// 返回 true 表示这是首次渲染完成
    fn tick(&mut self) -> bool {
        let now = Instant::now();
        if let Some(prev) = self.last {
            let dt = (now - prev).as_secs_f32() * 1000.0;
            self.intervals.push(dt);
            self.acc += dt;
            if dt > 25.0 {
                self.slow.push((self.acc, dt));
                if self.slow.len() > 64 {
                    self.slow.remove(0);
                }
            }
            if self.intervals.len() > 8192 {
                self.intervals.drain(0..4096);
            }
        }
        self.last = Some(now);
        if !self.first_done {
            self.first_done = true;
            return true;
        }
        false
    }

    /// (fps, p99 帧间隔ms, 卡顿帧数>25ms, 帧数)
    fn stats_since(&self, from: usize) -> (f32, f32, usize, usize) {
        let slice = &self.intervals[from.min(self.intervals.len())..];
        if slice.is_empty() {
            return (0.0, 0.0, 0, 0);
        }
        let avg = slice.iter().sum::<f32>() / slice.len() as f32;
        let mut sorted: Vec<f32> = slice.to_vec();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let p99 = sorted[(((sorted.len() as f32) * 0.99) as usize).min(sorted.len() - 1)];
        let jank = slice.iter().filter(|&&v| v > 25.0).count();
        (if avg > 0.0 { 1000.0 / avg } else { 0.0 }, p99, jank, slice.len())
    }
}

// ---------------- 进程内存 ----------------

#[repr(C)]
#[allow(non_snake_case)]
struct ProcessMemoryCounters {
    cb: u32,
    PageFaultCount: u32,
    PeakWorkingSetSize: usize,
    WorkingSetSize: usize,
    QuotaPeakPagedPoolUsage: usize,
    QuotaPagedPoolUsage: usize,
    QuotaPeakNonPagedPoolUsage: usize,
    QuotaNonPagedPoolUsage: usize,
    PagefileUsage: usize,
    PeakPagefileUsage: usize,
    PrivateUsage: usize,
    /// 专属工作集，与任务管理器「内存」列一致
    PrivateWorkingSetSize: usize,
    SharedCommitUsage: usize,
}

extern "system" {
    fn GetCurrentProcess() -> isize;
    fn K32GetProcessMemoryInfo(process: isize, counters: *mut ProcessMemoryCounters, cb: u32) -> i32;
}

#[repr(C)]
struct FileTime {
    low: u32,
    high: u32,
}

extern "system" {
    fn GetProcessTimes(
        process: isize,
        creation: *mut FileTime,
        exit: *mut FileTime,
        kernel: *mut FileTime,
        user: *mut FileTime,
    ) -> i32;
}

/// 进程累计 CPU 秒数（内核 + 用户）
fn cpu_secs() -> f64 {
    let mut c = FileTime { low: 0, high: 0 };
    let mut e = FileTime { low: 0, high: 0 };
    let mut k = FileTime { low: 0, high: 0 };
    let mut u = FileTime { low: 0, high: 0 };
    unsafe {
        if GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) == 0 {
            return 0.0;
        }
    }
    let f = |t: &FileTime| ((t.high as u64) << 32 | t.low as u64) as f64 / 1e7;
    f(&k) + f(&u)
}

/// 相对某一起点的平均 CPU 占用（按单核百分比，可 >100，除以逻辑核数即任务管理器口径）
fn cpu_percent(base: f64, since: Instant) -> f64 {
    let secs = since.elapsed().as_secs_f64();
    if secs <= 0.0 {
        return 0.0;
    }
    (cpu_secs() - base) / secs * 100.0
}

fn mem_mb() -> (f64, f64) {
    let mut c = ProcessMemoryCounters {
        cb: std::mem::size_of::<ProcessMemoryCounters>() as u32,
        PageFaultCount: 0,
        PeakWorkingSetSize: 0,
        WorkingSetSize: 0,
        QuotaPeakPagedPoolUsage: 0,
        QuotaPagedPoolUsage: 0,
        QuotaPeakNonPagedPoolUsage: 0,
        QuotaNonPagedPoolUsage: 0,
        PagefileUsage: 0,
        PeakPagefileUsage: 0,
        PrivateUsage: 0,
        PrivateWorkingSetSize: 0,
        SharedCommitUsage: 0,
    };
    unsafe {
        if K32GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut c,
            std::mem::size_of::<ProcessMemoryCounters>() as u32,
        ) == 0
        {
            return (0.0, 0.0);
        }
    }
    (
        c.WorkingSetSize as f64 / 1048576.0,
        c.PrivateWorkingSetSize as f64 / 1048576.0,
    )
}

#[repr(C)]
#[derive(Clone, Copy)]
struct WorkingSetExInfo {
    virtual_address: usize,
    virtual_attributes: usize,
}

#[repr(C)]
struct MemoryBasicInfo {
    base_address: usize,
    allocation_base: usize,
    allocation_protect: u32,
    partition_id: u16,
    region_size: usize,
    state: u32,
    protect: u32,
    kind: u32,
}

#[repr(C)]
#[allow(non_snake_case)]
struct ModuleInfo {
    lpBaseOfDll: usize,
    SizeOfImage: u32,
    EntryPoint: usize,
}

extern "system" {
    fn QueryWorkingSetEx(process: isize, buffer: *mut std::ffi::c_void, cb: u32) -> i32;
    fn VirtualQueryEx(
        process: isize,
        address: usize,
        info: *mut MemoryBasicInfo,
        len: usize,
    ) -> usize;
    fn K32EnumProcessModules(
        process: isize,
        modules: *mut isize,
        cb: u32,
        needed: *mut u32,
    ) -> i32;
    fn K32GetModuleInformation(
        process: isize,
        module: isize,
        info: *mut ModuleInfo,
        cb: u32,
    ) -> i32;
    fn K32GetModuleBaseNameW(process: isize, module: isize, name: *mut u16, n: u32) -> u32;
}

/// 专用口径的内存分解：把工作集逐页分桶，用来判断「commit 冲高」是本进程独占还是共享驱动页。
/// 返回 (ws, pws, 私有 commit, 共享 commit, 私有页, image 页, mapped 页, 共享页, 命中共享页)
pub fn mem_detail() -> (f64, f64, f64, f64, f64, f64, f64, f64, f64) {
    let mut c = ProcessMemoryCounters {
        cb: std::mem::size_of::<ProcessMemoryCounters>() as u32,
        PageFaultCount: 0,
        PeakWorkingSetSize: 0,
        WorkingSetSize: 0,
        QuotaPeakPagedPoolUsage: 0,
        QuotaPagedPoolUsage: 0,
        QuotaPeakNonPagedPoolUsage: 0,
        QuotaNonPagedPoolUsage: 0,
        PagefileUsage: 0,
        PeakPagefileUsage: 0,
        PrivateUsage: 0,
        PrivateWorkingSetSize: 0,
        SharedCommitUsage: 0,
    };
    unsafe {
        if K32GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut c,
            std::mem::size_of::<ProcessMemoryCounters>() as u32,
        ) == 0
        {
            return (0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
        }
    }
    let mb = |v: f64| v / 1048576.0;
    // 逐区域算：区域类型（私有/映射/映像） + 区域内有效页数 + 其中的共享页
    let (mut priv_b, mut img_b, mut map_b, mut shared_b, mut shared_hit_b) = (0u64, 0u64, 0u64, 0u64, 0u64);
    let page = 4096usize;
    let mut addr = 0usize;
    let mut info = MemoryBasicInfo {
        base_address: 0,
        allocation_base: 0,
        allocation_protect: 0,
        partition_id: 0,
        region_size: 0,
        state: 0,
        protect: 0,
        kind: 0,
    };
    unsafe {
        while VirtualQueryEx(
            GetCurrentProcess(),
            addr,
            &mut info,
            std::mem::size_of::<MemoryBasicInfo>(),
        ) == std::mem::size_of::<MemoryBasicInfo>()
        {
            let base = info.base_address;
            let size = info.region_size;
            if size == 0 || base < addr {
                break;
            }
            if info.state == 0x1000 {
                // MEM_COMMIT：只对这一区域内的页查工作集
                let pages = size.div_ceil(page);
                let mut buf = vec![
                    WorkingSetExInfo { virtual_address: 0, virtual_attributes: 0 };
                    pages
                ];
                for (i, e) in buf.iter_mut().enumerate() {
                    e.virtual_address = base + i * page;
                }
                let cb = (buf.len() * std::mem::size_of::<WorkingSetExInfo>()) as u32;
                if QueryWorkingSetEx(GetCurrentProcess(), buf.as_mut_ptr() as *mut _, cb) != 0 {
                    for e in &buf {
                        let f = e.virtual_attributes;
                        if f & 1 == 0 {
                            continue; // 不在工作集
                        }
                        let mut b = match info.kind {
                            0x1000000 => &mut img_b,
                            0x40000 => &mut map_b,
                            _ => &mut priv_b,
                        };
                        *b += page as u64;
                        if (f >> 15) & 1 == 1 {
                            shared_b += page as u64;
                            if (f >> 1) & 7 > 1 {
                                shared_hit_b += page as u64;
                            }
                        }
                    }
                }
            }
            addr = base.saturating_add(size);
            if addr < base {
                break;
            }
        }
    }
    (
        mb(c.WorkingSetSize as f64),
        mb(c.PrivateWorkingSetSize as f64),
        mb(c.PrivateUsage as f64),
        mb(c.SharedCommitUsage as f64),
        mb(priv_b as f64),
        mb(img_b as f64),
        mb(map_b as f64),
        mb(shared_b as f64),
        mb(shared_hit_b as f64),
    )
}

/// 缓存/驱动类映像的驻留大小，用来确认「commit 冲高」是否来自 GL 驱动（opengl32 / igdumdim64 / nvoglv64 …）
pub fn image_modules() -> Vec<(String, f64)> {
    let mut mods = vec![0isize; 1024];
    let mut needed = 0u32;
    let mut out = Vec::new();
    unsafe {
        if K32EnumProcessModules(
            GetCurrentProcess(),
            mods.as_mut_ptr(),
            (mods.len() * std::mem::size_of::<isize>()) as u32,
            &mut needed,
        ) == 0
        {
            return out;
        }
        let n = (needed as usize / std::mem::size_of::<isize>()).min(mods.len());
        for &m in mods.iter().take(n) {
            let mut mi = ModuleInfo { lpBaseOfDll: 0, SizeOfImage: 0, EntryPoint: 0 };
            if K32GetModuleInformation(
                GetCurrentProcess(),
                m,
                &mut mi,
                std::mem::size_of::<ModuleInfo>() as u32,
            ) == 0
            {
                continue;
            }
            let mut name = [0u16; 260];
            let len = K32GetModuleBaseNameW(GetCurrentProcess(), m, name.as_mut_ptr(), 260);
            if len == 0 {
                continue;
            }
            let name = String::from_utf16_lossy(&name[..len as usize]);
            out.push((name, mi.SizeOfImage as f64 / 1048576.0));
        }
    }
    out.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    out.truncate(4);
    out
}

// ---------------- 应用状态 ----------------

/// 打一行内存分解（专用口径：分桶 + 私有/共享 commit + 驻留模块）
fn log_mem_detail(label: &str) {
    let t0 = Instant::now();
    let (ws, pws, pc, sc, p, img, map, shared, shared_multi) = mem_detail();
    let mods: Vec<String> = image_modules().iter().map(|(n, m)| format!("{n}={m:.0}MB")).collect();
    let ms = t0.elapsed().as_secs_f32() * 1000.0;
    dlog(&format!(
        "MEMDETAIL {label} ws={ws:.1} pws={pws:.1} commit_private={pc:.1} commit_shared={sc:.1} pages_private={p:.1} pages_image={img:.1} pages_mapped={map:.1} pages_shared={shared:.1} pages_shared_multi={shared_multi:.1} mods=[{}] scan={ms:.1}ms",
        mods.join(",")
    ));
}

enum AudioEvent {
    Ended,
}

struct AppState {
    db: Arc<Db>,
    covers: Arc<covers::CoverCache>,
    /// 当前数据目录（library.db 与 covers 所在位置）
    data_dir: PathBuf,
    engine: Option<audio::Engine>,
    lib_rx: Option<Receiver<library::LibEvent>>,
    audio_rx: Receiver<AudioEvent>,
    lyrics_model: Rc<VecModel<LyricItem>>,
    /// 浏览页行窗口（六个页面共用，切页时重灌）
    list: ListView,
    /// 详情页行窗口
    detail: ListView,
    total: usize,
    current_id: Option<i64>,
    current_idx: Option<usize>,
    cur_duration: f64,
    cur_lyrics: Vec<(f64, String)>,
    cur_cover: Option<u64>,
    /// 已解码但还没提交给 UI 的列表封面（每 tick 限量提交，避免同帧批量上传纹理）
    cover_backlog: std::collections::VecDeque<((u64, u32), SharedPixelBuffer<Rgba8Pixel>)>,
    /// 已收藏的曲目 id（行上的 ♥ 状态与播放条共用）
    fav: std::collections::HashSet<i64>,
    search_q: String,
    /// 统计口径：累计收听达到曲目时长的百分比（80/85/90/95/100）
    stats_pct: i32,
    /// 详情页来自哪个路由（返回用）
    detail_origin: i32,
    /// 详情页大封面（原图）的哈希，异步到位后填图
    detail_cover: Option<u64>,
    scroll_test_until: Option<Instant>,
    scroll_dir: f32,
    scroll_tick: u32,
    frame_from: usize,
    slow_from: usize,
    auto: Option<AutoPilot>,
    peak_ws: f64,
    peak_pv: f64,
    queue: queue::Queue,
    /// 启动时从库中读出的上次进度，等列表就绪后恢复
    restore: Option<(i64, f64)>,
    session_at: Instant,
    boot_at: Instant,
    cpu_base: f64,
    /// 覆盖式切页：0 空闲，1 遮罩变浓，2 遮罩变淡
    nav_phase: u8,
    nav_veil: f32,
    nav_pending: Option<i32>,
    nav_last: Instant,
    /// 遮盖到 85% 时预取的下一个路由数据，落点帧直接套用（落点不查库）
    nav_stage: Option<StagedRoute>,
    /// 过渡期间实际提交给 UI 的幕布档位数与起点（用于量化「几帧一跳」）
    nav_steps: u32,
    nav_t0: Instant,
    /// 黑胶唱盘当前角度（度）
    vinyl_angle: f32,
    /// 上次推进角度的时刻（dt 用作上限 0.1s）
    vinyl_last: Instant,
    /// 角度有未落盘的推进
    vinyl_dirty: bool,
    vinyl_saved_at: Instant,
    vinyl_was_playing: bool,
    /// 详情页当前打开的对象（刷新歌单用）
    detail_sel: Option<Sel>,
    /// 弹窗行为：0 关，1 选歌单，2 重命名，3 描述，4 新建歌单，5 清空歌单，6 删除歌单，7 清空最近播放
    modal: i32,
    /// 选歌单时待加入的曲目，以及候选歌单 id（与弹窗列表同序）
    picker_track: Option<i64>,
    picker_ids: Vec<i64>,
    // ---- P7 迷你窗 / 托盘 / 设置 ----
    /// 当前是否迷你窗
    mini: bool,
    /// 进入迷你前的普通窗口尺寸与位置（物理像素）
    normal_size: (u32, u32),
    normal_pos: (i32, i32),
    /// 进入迷你前是否最大化
    normal_max: bool,
    /// 最近一次迷你切换时刻（切换后短时间内不读窗口尺寸，避免读到过渡值）
    mini_at: Instant,
    /// 关闭主窗口时隐藏到托盘（false = 直接退出）
    close_tray: bool,
    /// 沉浸模式（隐藏顶栏底栏 + 最大化）
    immersive: bool,
    /// 当前窗口不透明度
    opacity: f32,
    // ---- P8 标签编辑 / 在线元数据 ----
    meta_tx: Sender<MetaEvent>,
    meta_rx: Receiver<MetaEvent>,
    /// 编辑器当前曲目 id（None 表示未打开）
    editing: Option<i64>,
    /// 在线歌词候选与选中的下标
    lrc_hits: Vec<online::LrcHit>,
    /// 在线封面候选（含缩略图字节）
    caa_hits: Vec<(online::CoverHit, Vec<u8>)>,
    /// 批量多选模式
    select_mode: bool,
    /// 批量多选
    selected: std::collections::HashSet<i64>,
    /// 批量匹配取消标记
    batch_cancel: Option<Arc<AtomicBool>>,
    /// 标签页：已匹配、尚未写盘的结果（按曲目 id）
    tag_pending: std::collections::HashMap<i64, PendingTag>,
    /// 标签页批量匹配的取消标记
    tag_batch_cancel: Option<Arc<AtomicBool>>,
    /// 标签页左栏当前展示的曲目 id
    tag_detail_id: Option<i64>,
    /// 单曲匹配候选列表（弹层里展示、确认时取用）
    tag_cands: Vec<TagCand>,
    tag_cand_id: Option<i64>,
    /// 独立歌词编辑页：曲目 id、模式（0 内嵌 / 1 同目录 .lrc）、逐行 (时间戳, 文本)
    lyr_edit_id: Option<i64>,
    lyr_edit_mode: i32,
    lyr_edit_synced: bool,
    lyr_edit_lines: Vec<(String, String)>,
    // ---- 收听时长统计 ----
    /// 当前这次播放的历史行 id（None 表示没在记录）
    play_log_id: Option<i64>,
    /// 本次播放实际累计的墙钟毫秒（暂停不计）
    play_accum_ms: i64,
    /// 上次落盘的累计值，减少无谓写入
    play_flushed_ms: i64,
    /// 上次累计时刻
    play_tick_at: Instant,
    /// 统计页时间格粒度：0 周，1 月，2 年
    stats_gran: i32,
    /// 各粒度往回翻的期数（0 = 本期）
    stats_back: [i32; 3],
    /// 周视图起始：0 周日 / 1 周一
    stats_week_start: i32,
    /// 各列表排序：0 曲库 1 专辑 2 艺人 3 歌单 4 收藏 5 搜索 6 最近播放 7 详情
    sorts: [i32; 8],
    /// 各列表排序方向：true = 倒序（时间/次数类默认倒序）
    sort_desc: [bool; 8],
    /// 播放页「返回来源列表」的目标路由
    now_origin: i32,
    /// 启动参数 --play-id 指定的待播放曲目（等库就绪后执行）
    start_play: Option<i64>,
    /// 进度条点击后短暂锁定显示位置（目标比例, 时刻），避免引擎尚未 seek 完成时闪回旧位置
    seek_hold: Option<(f32, Instant)>,
    /// 播放页歌词手动滚动的时刻（5 秒无新滚动则恢复跟随；暂停时暂停计时）
    lyric_free_at: Option<Instant>,
    /// 播放页封面模式：0 黑胶旋转，1 大封面静止
    cover_mode: i32,
    /// 静音前的音量（点音量图标恢复用）
    vol_before_mute: Option<f32>,
    /// 右键菜单当前指向的曲目 id
    menu_id: Option<i64>,
    /// 右键菜单来自详情页（歌单内「移除」语义不同）
    menu_from_detail: bool,
}

/// 后台任务回传（网络 / 写盘）
enum MetaEvent {
    /// 编辑器数据准备完成：(曲目 id, 文件元数据)
    Editor(Box<Result<(i64, metadata::FileMeta), String>>),
    /// 在线歌词检索结果
    Lrc(Result<Vec<online::LrcHit>, String>),
    /// 在线封面检索结果（缩略图字节）
    Caa(Result<Vec<(online::CoverHit, Vec<u8>)>, String>),
    /// 写回完成：成功后由主线程回填数据库与界面
    Written(Box<Written>),
    /// 批量进度
    Batch { done: usize, total: usize, write: usize, skip: usize, cand: usize, finished: bool },
    /// 标签页单曲匹配：候选列表（缩略图已备好），等用户自己确认
    TagCands(Box<Result<(i64, Vec<TagCand>), String>>),
    /// 用户确认某条候选后的待保存内容：(曲目 id, 待保存内容, 状态文案)
    TagApplied(Box<(i64, PendingTag, String)>),
    /// 歌词编辑页：读取完成（内嵌或 .lrc）
    LyricsEdit(Box<Result<LyricsEditData, String>>),
    /// 标签页批量匹配：逐首结果（只进内存，等「保存」再写盘）
    TagBatchItem(Box<(i64, PendingTag)>),
    /// 标签页批量匹配进度
    TagBatch { done: usize, total: usize, ok: usize, fail: usize, finished: bool, stopped: bool },
    /// 标签页保存进度
    TagSave { done: usize, total: usize, ok: usize, fail: usize, note: String, finished: bool },
    /// 标签页左栏：读取完成的标签详情
    TagDetail(Box<Result<(i64, metadata::FileMeta), String>>),
}

struct Written {
    id: i64,
    /// 成功时的落盘结果
    result: Result<(), String>,
    note: String,
    /// 写回后重读到的元数据（仅成功时）
    meta: Option<metadata::FileMeta>,
    mtime: i64,
    size: i64,
    cover: Option<u64>,
}

// ---------------- 自动测量（--auto / --scroll-bench） ----------------

#[derive(Clone)]
enum AutoAct {
    Play(usize),
    Next,
    ScrollTest,
    Log(&'static str),
    SetShuffle(bool),
    SetRepeat(i32),
    /// 切到指定路由页（P3 动效验收用）
    Route(i32),
    /// 重置帧统计起点
    FrameMark,
    /// 输出帧统计（label 用静态串）
    FrameReport(&'static str),
    Exit,
}

struct AutoPilot {
    start: Option<Instant>,
    schedule: Vec<(f32, AutoAct)>,
    next: usize,
    /// >0 时按该间隔自动打 MEM 行（长播测试用）
    mem_every: f32,
    next_mem: f32,
}

/// `--stress` 场景。返回 (计划, 内存采样间隔秒)
fn build_stress(mode: &str) -> (Vec<(f32, AutoAct)>, f32) {
    let mut v: Vec<(f32, AutoAct)> = Vec::new();
    let mut mem_every = 0.0;
    match mode {
        // 连续切歌：0.25s 一首，共 60 首
        "skip" => {
            v.push((1.0, AutoAct::Play(0)));
            for k in 0..60 {
                v.push((1.8 + k as f32 * 0.25, AutoAct::Next));
            }
            v.push((18.0, AutoAct::Log("SKIP_END")));
            v.push((28.0, AutoAct::Log("SKIP_SETTLE_10S")));
            v.push((29.0, AutoAct::Exit));
        }
        // 长播 10 分钟以上
        "long" => {
            v.push((1.0, AutoAct::Play(0)));
            v.push((620.0, AutoAct::Log("LONG_END")));
            v.push((622.0, AutoAct::Exit));
            mem_every = 30.0;
        }
        // 随机 / 循环状态检查
        "queue" => {
            v.push((1.0, AutoAct::SetShuffle(true)));
            v.push((1.1, AutoAct::Play(0)));
            for k in 0..12 {
                v.push((1.6 + k as f32 * 0.8, AutoAct::Next));
            }
            v.push((12.0, AutoAct::SetRepeat(2)));
            v.push((12.1, AutoAct::Log("REPEAT_ONE_ON")));
            v.push((15.0, AutoAct::SetRepeat(0)));
            v.push((15.1, AutoAct::Next));
            v.push((17.0, AutoAct::SetShuffle(false)));
            v.push((17.1, AutoAct::Log("QUEUE_END")));
            v.push((18.0, AutoAct::Exit));
            mem_every = 5.0;
        }
        // 路由与切页动效：8 个页面来回切两轮
        "route" => {
            v.push((1.0, AutoAct::FrameMark));
            v.push((1.05, AutoAct::Play(0)));
            for k in 0..16 {
                v.push((1.4 + k as f32 * 0.9, AutoAct::Route((k % 8) as i32)));
            }
            v.push((16.0, AutoAct::FrameReport("ROUTE_END")));
            v.push((17.0, AutoAct::Exit));
        }
        // 对照：只切轻量页（跳过曲库网格页）
        "route_light" => {
            v.push((1.0, AutoAct::FrameMark));
            for k in 0..14 {
                v.push((1.4 + k as f32 * 0.9, AutoAct::Route(1 + (k % 7) as i32)));
            }
            v.push((15.0, AutoAct::FrameReport("ROUTE_LIGHT_END")));
            v.push((16.0, AutoAct::Exit));
        }
        // 只验证退出恢复
        _ => {
            v.push((2.0, AutoAct::Log("RESTORE_CHECK")));
            v.push((4.0, AutoAct::Exit));
        }
    }
    v.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    (v, mem_every)
}

fn build_schedule(fast: bool) -> Vec<(f32, AutoAct)> {
    if fast {
        return vec![
            (0.5, AutoAct::Log("AUTO_IDLE")),
            (1.0, AutoAct::Play(0)),
            (3.0, AutoAct::Log("PLAY_T2")),
            (4.0, AutoAct::ScrollTest),
            (16.5, AutoAct::Log("SCROLL_END")),
            (28.5, AutoAct::Log("SCROLL_SETTLE_12S")),
            (29.5, AutoAct::Exit),
        ];
    }
    let mut v: Vec<(f32, AutoAct)> = vec![
        (1.0, AutoAct::Log("AUTO_IDLE")),
        (3.0, AutoAct::Play(0)),
        (20.0, AutoAct::Log("PLAY_T20")),
        (90.0, AutoAct::Log("PLAY_T90")),
        (150.0, AutoAct::Log("PLAY_T150")),
        (190.0, AutoAct::Log("SWITCH_DONE")),
        (195.0, AutoAct::ScrollTest),
        (208.0, AutoAct::Log("SCROLL_SETTLE_0S")),
        (220.0, AutoAct::Log("SCROLL_SETTLE_12S")),
        (222.0, AutoAct::Exit),
    ];
    for k in 0..10 {
        v.push((155.0 + k as f32 * 3.0, AutoAct::Next));
    }
    v.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    v
}

fn fmt_time(secs: f64) -> String {
    if !secs.is_finite() || secs <= 0.0 {
        return "00:00".into();
    }
    let s = secs as u64;
    format!("{:02}:{:02}", s / 60, s % 60)
}

/// 从封面缩略图取主色：饱和、中等亮度的像素权重更高；
/// 同时给出一个同色系更深的版本，供播放页背景渐变使用。
fn accent_pair(buf: &SharedPixelBuffer<Rgba8Pixel>) -> (slint::Color, slint::Color) {
    let w = buf.width() as usize;
    let h = buf.height() as usize;
    let px = buf.as_slice();
    let (mut rs, mut gs, mut bs, mut wsum) = (0f32, 0f32, 0f32, 0f32);
    let step = ((w * h) / 4096).max(1);
    let mut i = 0;
    while i < w * h {
        let p = px[i];
        let (r, g, b) = (p.r as f32, p.g as f32, p.b as f32);
        let max = r.max(g).max(b);
        let min = r.min(g).min(b);
        let sat = if max > 1.0 { (max - min) / max } else { 0.0 };
        let lum = (0.2126 * r + 0.7152 * g + 0.0722 * b) / 255.0;
        let weight = (0.15 + sat) * (1.0 - (lum - 0.5).abs() * 1.4).max(0.05);
        rs += r * weight;
        gs += g * weight;
        bs += b * weight;
        wsum += weight;
        i += step;
    }
    let (r, g, b) = if wsum <= 0.0 {
        (124.0, 92.0, 255.0)
    } else {
        (rs / wsum, gs / wsum, bs / wsum)
    };
    // 提亮到能压在深色底上，同时保留色相
    let lift = |v: f32| -> u8 { (v * 0.75 + 40.0).clamp(0.0, 255.0) as u8 };
    let accent = slint::Color::from_rgb_u8(lift(r), lift(g), lift(b));
    let deep = slint::Color::from_rgb_u8(
        (r * 0.28 + 18.0) as u8,
        (g * 0.28 + 18.0) as u8,
        (b * 0.28 + 24.0) as u8,
    );
    (accent, deep)
}

/// 播放页背景：取封面主色的色相，把饱和度/亮度压进深色可读区间
fn bg_pair(accent: slint::Color) -> (slint::Color, slint::Color) {
    let (r, g, b) = (
        accent.red() as f32 / 255.0,
        accent.green() as f32 / 255.0,
        accent.blue() as f32 / 255.0,
    );
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) / 2.0;
    let d = max - min;
    let s = if d <= 0.0001 {
        0.0
    } else {
        d / (1.0 - (2.0 * l - 1.0).abs())
    };
    if s < 0.04 {
        // 封面近乎黑白：保持中性深色，不硬造色相
        return (
            slint::Color::from_rgb_u8(23, 23, 30),
            slint::Color::from_rgb_u8(8, 8, 12),
        );
    }
    let h = if d <= 0.0001 {
        0.0
    } else if max == r {
        (((g - b) / d) % 6.0 + 6.0) % 6.0
    } else if max == g {
        (b - r) / d + 2.0
    } else {
        (r - g) / d + 4.0
    } * 60.0;
    let s = s.clamp(0.22, 0.52);
    let top = hsl_to_rgb(h, s, 0.18);
    let bottom = hsl_to_rgb(h, s * 0.7, 0.045);
    (
        slint::Color::from_rgb_u8(top.0, top.1, top.2),
        slint::Color::from_rgb_u8(bottom.0, bottom.1, bottom.2),
    )
}

fn hsl_to_rgb(h: f32, s: f32, l: f32) -> (u8, u8, u8) {
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let hp = h / 60.0;
    let x = c * (1.0 - (hp % 2.0 - 1.0).abs());
    let (r1, g1, b1) = match hp as i32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = l - c / 2.0;
    let to = |v: f32| ((v + m) * 255.0).clamp(0.0, 255.0) as u8;
    (to(r1), to(g1), to(b1))
}

/// 数据目录的指针文件：固定在系统盘 APPDATA，库本身默认放 D 盘。
fn data_dir_pointer() -> PathBuf {
    appdata_dir().join("data-dir.txt")
}

fn appdata_dir() -> PathBuf {
    std::env::var("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."))
        .join("Yotium")
}

/// 默认数据目录：优先 D 盘（不占系统盘），没有 D 盘才退回 APPDATA。
fn default_data_dir() -> PathBuf {
    if PathBuf::from("D:\\").exists() {
        PathBuf::from("D:\\Yotium")
    } else {
        appdata_dir().join("data")
    }
}

fn data_dir(args: &[String]) -> PathBuf {
    if let Some(pos) = args.iter().position(|a| a == "--data") {
        if let Some(d) = args.get(pos + 1) {
            return PathBuf::from(d);
        }
    }
    if let Ok(s) = std::fs::read_to_string(data_dir_pointer()) {
        let s = s.trim();
        if !s.is_empty() {
            return PathBuf::from(s);
        }
    }
    default_data_dir()
}

fn state_data_dir(state: &Rc<RefCell<AppState>>) -> PathBuf {
    state.borrow().data_dir.clone()
}

/// 旧版本把库放在 APPDATA（系统盘）。首次升级到「默认 D 盘」时把库与封面缓存搬过去，
/// 已经用 `--data` 或手动设置过目录的则不动。
fn migrate_legacy_data_dir(args: &[String], dir: &std::path::Path) {
    if args.iter().any(|a| a == "--data") || data_dir_pointer().exists() {
        return;
    }
    let legacy = appdata_dir();
    if !legacy.join("library.db").is_file() || dir == legacy {
        return;
    }
    match move_data_dir(&legacy, dir) {
        Ok(()) => dlog(&format!("DATA_DIR_MIGRATE {} -> {}", legacy.display(), dir.display())),
        Err(e) => dlog(&format!("DATA_DIR_MIGRATE_FAIL {e}")),
    }
}

fn copy_dir_all(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let to = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_all(&entry.path(), &to)?;
        } else {
            std::fs::copy(entry.path(), &to)?;
        }
    }
    Ok(())
}

/// 更换数据目录：建目录 → 复制现有 library.db 与封面缓存 → 写指针文件（重启生效）。
fn move_data_dir(cur: &std::path::Path, new_dir: &std::path::Path) -> Result<(), String> {
    if cur == new_dir {
        return Ok(());
    }
    std::fs::create_dir_all(new_dir).map_err(|e| format!("创建目录失败：{e}"))?;
    let src_db = cur.join("library.db");
    let dst_db = new_dir.join("library.db");
    if src_db.exists() && !dst_db.exists() {
        std::fs::copy(&src_db, &dst_db).map_err(|e| format!("复制曲库数据库失败：{e}"))?;
        // WAL 里可能还有尚未 checkpoint 的最新改动，一起带过去才不丢数据
        for suffix in ["-wal", "-shm"] {
            let from = cur.join(format!("library.db{suffix}"));
            if from.exists() {
                let to = new_dir.join(format!("library.db{suffix}"));
                std::fs::copy(&from, &to).map_err(|e| format!("复制数据库日志失败：{e}"))?;
            }
        }
    }
    let src_covers = cur.join("covers");
    let dst_covers = new_dir.join("covers");
    if src_covers.is_dir() && !dst_covers.exists() {
        copy_dir_all(&src_covers, &dst_covers).map_err(|e| format!("复制封面缓存失败：{e}"))?;
    }
    let pointer = data_dir_pointer();
    if let Some(parent) = pointer.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建配置目录失败：{e}"))?;
    }
    std::fs::write(&pointer, new_dir.display().to_string())
        .map_err(|e| format!("写入数据目录设置失败：{e}"))?;
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let _ = START.set(Instant::now());
    let args: Vec<String> = std::env::args().collect();
    if let Some(pos) = args.iter().position(|a| a == "--log") {
        if let Some(path) = args.get(pos + 1) {
            if let Ok(f) = std::fs::File::create(path) {
                let _ = LOG_FILE.set(Mutex::new(f));
            }
        }
    }
    dlog("BOOT");

    let dir = data_dir(&args);
    // 「清除数据」重启后：先删旧库与缓存，再按空库初始化
    purge_after_clear(&dir);
    // 老版本数据在系统盘 APPDATA：首次升级搬到默认的 D 盘目录，避免升级后曲库变空
    migrate_legacy_data_dir(&args, &dir);
    let dir = data_dir(&args);
    let db = Arc::new(Db::open(&dir.join("library.db"))?);
    dlog(&format!("DB_OPEN {}", dir.join("library.db").display()));
    let covers = Arc::new(covers::CoverCache::new(dir.join("covers"), 48 * 1024 * 1024));

    // ---- 上次会话（曲目 / 进度 / 模式 / 音量） ----
    let mut q = queue::Queue::new();
    q.repeat = queue::Repeat::from_code(
        db.setting("session.repeat")
            .and_then(|v| v.parse::<i32>().ok())
            .unwrap_or(1),
    );
    q.shuffle = db.setting("session.shuffle").map(|v| v == "1").unwrap_or(false);
    let restore = db
        .setting("session.track")
        .and_then(|t| t.parse::<i64>().ok())
        .map(|id| {
            let pos = db
                .setting("session.pos")
                .and_then(|p| p.parse::<f64>().ok())
                .unwrap_or(0.0);
            (id, pos)
        });

    let app = AppWindow::new()?;
    // 根布局不再绑死宽高，初始尺寸在这里给（之后跟随窗口缩放/最大化）
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize::new(1120.0, 640.0)));
    // 设置先读出来：窗口创建后立刻灌进 UI，避免首帧闪一下默认值
    let cfg_close_tray = db.setting("ui.close_tray").map(|v| v != "0").unwrap_or(true);
    let cfg_opacity = db
        .setting("ui.opacity")
        .and_then(|v| v.parse::<f32>().ok())
        .unwrap_or(1.0)
        .clamp(0.4, 1.0);
    let cfg_theme = db
        .setting("ui.theme")
        .and_then(|v| v.parse::<i32>().ok())
        .unwrap_or(0)
        .clamp(0, 2);
    // 歌词字号（非当前行）/行距：设置页可调，播放页与编辑页共用
    let cfg_lyr_font = db
        .setting("lyr.font")
        .and_then(|v| v.parse::<f32>().ok())
        .unwrap_or(19.0)
        .clamp(14.0, 26.0);
    let cfg_lyr_gap = db
        .setting("lyr.gap")
        .and_then(|v| v.parse::<f32>().ok())
        .unwrap_or(54.0)
        .clamp(40.0, 90.0);
    // 统计口径：计入「听完」的收听进度百分比
    let stats_pct = db
        .setting("stat.pct")
        .and_then(|v| v.parse::<i32>().ok())
        .unwrap_or(90)
        .clamp(80, 100);
    app.set_shuffle_on(q.shuffle);
    app.set_repeat_mode(q.repeat.code());
    // 黑胶角度：接着上次停下的角度继续，避免归零与首帧跳动
    let vinyl0 = db
        .setting("vinyl.angle")
        .and_then(|v| v.parse::<f32>().ok())
        .unwrap_or(0.0)
        .rem_euclid(360.0);
    app.set_vinyl_angle(vinyl0);
    dlog(&format!(
        "VINYL_ANGLE load={vinyl0:.1} speed={VINYL_DEG_PER_SEC:.1}deg/s rev={:.2}s",
        360.0 / VINYL_DEG_PER_SEC
    ));
    let list_model = Rc::new(VecModel::<RowItem>::default());
    app.set_rows(ModelRc::from(list_model.clone()));
    let detail_model = Rc::new(VecModel::<RowItem>::default());
    app.set_detail_rows(ModelRc::from(detail_model.clone()));
    let lyrics_model = Rc::new(VecModel::<LyricItem>::default());
    app.set_lyrics(ModelRc::from(lyrics_model.clone()));

    let (audio_tx, audio_rx) = crossbeam_channel::unbounded::<AudioEvent>();
    let atx = audio_tx.clone();
    let engine = match audio::Engine::start(Arc::new(move || {
        let _ = atx.send(AudioEvent::Ended);
    })) {
        Ok(e) => Some(e),
        Err(err) => {
            dlog(&format!("AUDIO_INIT_FAIL {err}"));
            None
        }
    };
    if let Some(e) = &engine {
        e.set_volume(app.get_volume());
    }
    if let Some(v) = db.setting("session.volume").and_then(|s| s.parse::<f32>().ok()) {
        app.set_volume(v);
        if let Some(e) = &engine {
            e.set_volume(v);
        }
    }

    let (meta_tx, meta_rx) = crossbeam_channel::unbounded::<MetaEvent>();

    // 每个列表各自的排序，从 settings 读取（互不影响）
    let mut sorts = [0i32; 8];
    let mut sort_desc = [false; 8];
    for (i, key) in SORT_KEYS.iter().enumerate() {
        sorts[i] = db
            .setting(&format!("sort.{key}"))
            .and_then(|s| s.parse::<i32>().ok())
            .unwrap_or(0);
        sort_desc[i] = db
            .setting(&format!("sortdir.{key}"))
            .map(|v| v == "1")
            .unwrap_or_else(|| db::sort_default_desc(sorts[i]));
    }

    let cover_mode = db
        .setting("now.cover_mode")
        .and_then(|v| v.parse::<i32>().ok())
        .unwrap_or(0)
        .clamp(0, 1);

    let state = Rc::new(RefCell::new(AppState {
        db: db.clone(),
        covers: covers.clone(),
        data_dir: dir.clone(),
        engine,
        lib_rx: None,
        audio_rx,
        lyrics_model: lyrics_model.clone(),
        list: ListView::new(list_model.clone()),
        detail: ListView::new(detail_model.clone()),
        total: 0,
        current_id: None,
        current_idx: None,
        cur_duration: 0.0,
        cur_lyrics: Vec::new(),
        cur_cover: None,
        cover_backlog: std::collections::VecDeque::new(),
        fav: db.favorite_set(),
        search_q: String::new(),
        stats_pct,
        detail_origin: 0,
        detail_cover: None,
        scroll_test_until: None,
        scroll_dir: 1.0,
        scroll_tick: 0,
        frame_from: 0,
        slow_from: 0,
        auto: None,
        peak_ws: 0.0,
        peak_pv: 0.0,
        queue: q,
        restore,
        session_at: Instant::now(),
        boot_at: Instant::now(),
        cpu_base: cpu_secs(),
        nav_phase: 0,
        nav_veil: 0.0,
        nav_pending: None,
        nav_last: Instant::now(),
        nav_stage: None,
        nav_steps: 0,
        nav_t0: Instant::now(),
        vinyl_angle: vinyl0,
        vinyl_last: Instant::now(),
        vinyl_dirty: false,
        vinyl_saved_at: Instant::now(),
        vinyl_was_playing: false,
        detail_sel: None,
        modal: 0,
        picker_track: None,
        picker_ids: Vec::new(),
        mini: false,
        normal_size: (1120u32 * 5 / 4, 640u32 * 5 / 4),
        normal_pos: (20, 20),
        normal_max: false,
        mini_at: Instant::now(),
        close_tray: cfg_close_tray,
        immersive: false,
        opacity: cfg_opacity,
        meta_tx,
        meta_rx,
        editing: None,
        lrc_hits: Vec::new(),
        caa_hits: Vec::new(),
        select_mode: false,
        selected: std::collections::HashSet::new(),
        batch_cancel: None,
        tag_pending: std::collections::HashMap::new(),
        tag_batch_cancel: None,
        tag_detail_id: None,
        tag_cands: Vec::new(),
        tag_cand_id: None,
        lyr_edit_id: None,
        lyr_edit_mode: 0,
        lyr_edit_synced: false,
        lyr_edit_lines: Vec::new(),
        play_log_id: None,
        play_accum_ms: 0,
        play_flushed_ms: 0,
        play_tick_at: Instant::now(),
        stats_gran: 0,
        stats_back: [0; 3],
        stats_week_start: 1,
        sorts,
        sort_desc,
        now_origin: 0,
        start_play: None,
        seek_hold: None,
        lyric_free_at: None,
        cover_mode,
        vol_before_mute: None,
        menu_id: None,
        menu_from_detail: false,
    }));

    // ---- P7 设置：外观 / 源开关 / 窗口行为 ----
    app.set_cover_mode(cover_mode);
    app.set_cfg_close_tray(cfg_close_tray);
    app.set_cfg_opacity(cfg_opacity);
    app.set_cfg_theme(cfg_theme);
    app.set_cfg_lyr_font(cfg_lyr_font);
    app.set_cfg_lyr_gap(cfg_lyr_gap);
    app.set_cfg_stat_pct(stats_pct);
    app.set_cfg_lrclib(db.setting("net.lrclib").map(|v| v != "0").unwrap_or(true));
    app.set_cfg_itunes(db.setting("net.itunes").map(|v| v != "0").unwrap_or(true));
    app.set_cfg_coverart(db.setting("net.coverart").map(|v| v != "0").unwrap_or(true));
    app.set_cfg_exp_source(db.setting("net.exp").map(|v| v == "1").unwrap_or(true));
    app.set_cfg_tag_backup(db.setting("tag.backup").map(|v| v != "0").unwrap_or(true));
    app.set_cfg_autoplay(db.setting("play.autoplay").map(|v| v == "1").unwrap_or(false));
    app.set_cfg_data_dir(dir.display().to_string().into());
    // 标签匹配源：默认「自动」（中文源优先，失败再退 LRCLIB），用户不用配
    app.set_tag_source(
        db.setting("tag.source")
            .and_then(|v| v.parse::<i32>().ok())
            .map(|v| v.clamp(TAG_SOURCE_AUTO, TAG_SOURCE_LRC))
            .unwrap_or(TAG_SOURCE_AUTO),
    );
    app.set_about_text(
        format!(
            "Yotium {} · Rust + Slint 1.18 · 原生窗口（无 WebView）· 数据目录 {}",
            env!("CARGO_PKG_VERSION"),
            dir.display()
        )
        .into(),
    );
    sync_roots(&app, &state);
    dlog(&format!(
        "SETTINGS close_tray={cfg_close_tray} opacity={cfg_opacity:.2} theme={cfg_theme}"
    ));

    let frames = Arc::new(Mutex::new(FrameStats::new()));
    let fs = frames.clone();
    if app
        .window()
        .set_rendering_notifier(move |state, _api| {
            match state {
                RenderingState::BeforeRendering => {
                    fs.lock().unwrap().begin();
                }
                RenderingState::AfterRendering => {
                    let first = {
                        let mut guard = fs.lock().unwrap();
                        guard.end()
                    };
                    if first {
                        dlog("FIRST_FRAME_RENDERED");
                    }
                }
                _ => {}
            }
        })
        .is_err()
    {
        dlog("RENDERING_NOTIFIER_UNAVAILABLE");
    }

    // ---- 回调 ----
    {
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_scan_requested(move || {
            dlog("UI_SCAN_CLICK");
            if let Some(d) = rfd::FileDialog::new()
                .set_title("选择音乐文件夹")
                .pick_folder()
            {
                st.borrow().db.add_root(&d.to_string_lossy());
                start_scan(&app2, &st);
            }
        });
    }
    {
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_row_clicked(move |idx| {
            if toggle_select_at(&app2, &st, idx.max(0) as usize) {
                return;
            }
            activate_browse(&app2, &st, idx.max(0) as usize);
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_row_fav(move |idx| {
            toggle_fav_at(&app2, &st, idx.max(0) as usize, false);
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_row_add(move |idx| {
            let row = row_at_browse(&st, idx.max(0) as usize);
            if let Some(RowData { sel: Sel::Track(id), .. }) = row {
                open_picker(&app2, &st, id);
            }
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_detail_row_clicked(move |idx| {
            activate_detail(&app2, &st, idx.max(0) as usize);
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_detail_row_fav(move |idx| {
            toggle_fav_at(&app2, &st, idx.max(0) as usize, true);
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_detail_row_add(move |idx| {
            let row = row_at_detail(&st, idx.max(0) as usize);
            if let Some(RowData { sel: Sel::Track(id), .. }) = row {
                open_picker(&app2, &st, id);
            }
        });
        // ---- 列表交互：单击只选中、双击播放、右键菜单、专辑/艺人跳转 ----
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_row_selected(move |idx| {
            let idx = idx.max(0) as usize;
            if toggle_select_at(&app2, &st, idx) {
                return;
            }
            app2.set_list_sel(idx as i32);
            app2.set_detail_sel(-1);
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_row_activated(move |idx| {
            activate_browse(&app2, &st, idx.max(0) as usize);
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_detail_row_selected(move |idx| {
            app2.set_detail_sel(idx.max(0));
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_detail_row_activated(move |idx| {
            activate_detail(&app2, &st, idx.max(0) as usize);
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_row_menu(move |idx, rx, ry, rh| {
            open_row_menu(&app2, &st, idx.max(0) as usize, false, rx, ry, rh);
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_detail_row_menu(move |idx, rx, ry, rh| {
            open_row_menu(&app2, &st, idx.max(0) as usize, true, rx, ry, rh);
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_row_album(move |idx| {
            jump_to_album(&app2, &st, idx.max(0) as usize, false);
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_row_artist_part(move |idx, part| {
            jump_to_artist(&app2, &st, idx.max(0) as usize, part, false);
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_detail_row_album(move |idx| {
            jump_to_album(&app2, &st, idx.max(0) as usize, true);
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_detail_row_artist_part(move |idx, part| {
            jump_to_artist(&app2, &st, idx.max(0) as usize, part, true);
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_track_menu_action(move |action| {
            track_menu_action(&app2, &st, action);
        });
    }
    {
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_detail_back(move || {
            let origin = st.borrow().detail_origin;
            nav_to(&app2, &st, origin);
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_detail_play_all(move || {
            let ids = st.borrow().detail.all_ids.clone();
            if let Some(id) = ids.first().copied() {
                st.borrow_mut().queue.sync_ids(ids);
                play_track(&app2, &st, id, 0.0, true);
            }
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_playlist_create(move || {
            st.borrow_mut().picker_track = None;
            open_prompt(
                &app2,
                &st,
                4,
                "新建歌单",
                "给歌单起个名字（可留空，默认「我的歌单 N」）",
                "",
                "创建",
                false,
            );
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_search_changed(move |q| {
            let q = q.to_string();
            if st.borrow().search_q == q {
                return;
            }
            st.borrow_mut().search_q = q;
            if app2.get_route() == 5 {
                reload_search(&app2, &st);
            }
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_toggle_current_fav(move || {
            let id = st.borrow().current_id;
            let Some(id) = id else {
                flash_status(&app2, "还没有在播的曲目");
                return;
            };
            let on = st.borrow().db.toggle_favorite(id);
            {
                let mut guard = st.borrow_mut();
                let s = &mut *guard;
                if on {
                    s.fav.insert(id);
                } else {
                    s.fav.remove(&id);
                }
                refresh_fav_flags(&mut s.list, &s.fav);
                refresh_fav_flags(&mut s.detail, &s.fav);
            }
            app2.set_is_fav(on);
            flash_status(&app2, if on { "已收藏" } else { "已取消收藏" });
            if app2.get_route() == 4 {
                enter_route(&app2, &st, 4);
            }
            dlog(&format!("FAV id={id} on={on} from=bar"));
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_add_current(move || {
            let id = st.borrow().current_id;
            match id {
                Some(id) => open_picker(&app2, &st, id),
                None => flash_status(&app2, "还没有在播的曲目"),
            }
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_open_now(move || {
            nav_to(&app2, &st, 6);
        });
        // 底栏歌曲信息点击：记下当前所在页作为来源，再进播放页；再点一次走 now-back 原路返回
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_open_now_from(move |from| {
            {
                let mut s = st.borrow_mut();
                s.now_origin = from;
            }
            app2.set_now_origin(from);
            dlog(&format!("UI_NOW_OPEN from={from}"));
            nav_to(&app2, &st, 6);
        });
        // ---- 歌单管理 ----
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_detail_rename(move || {
            let Some(pid) = detail_playlist(&st) else { return };
            let name = {
                let s = st.borrow();
                s.db.playlists().into_iter().find(|p| p.id == pid).map(|p| p.name).unwrap_or_default()
            };
            open_prompt(&app2, &st, 2, "重命名歌单", "回车或点「保存」生效", &name, "保存", false);
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_detail_desc(move || {
            let Some(pid) = detail_playlist(&st) else { return };
            let desc = st.borrow().db.playlist_desc(pid);
            open_prompt(&app2, &st, 3, "歌单描述", "描述可选，留空即不显示", &desc, "保存", false);
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_detail_clear(move || {
            if detail_playlist(&st).is_none() {
                return;
            }
            open_confirm(&app2, &st, 5, "清空歌单", "歌单里的曲目会被移除，曲库文件不受影响。", "清空");
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_detail_delete(move || {
            if detail_playlist(&st).is_none() {
                return;
            }
            open_confirm(&app2, &st, 6, "删除歌单", "歌单及其条目会一起删除，曲库文件不受影响。", "删除");
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_detail_row_up(move |abs| move_detail_item(&app2, &st, abs as usize, true));
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_detail_row_down(move |abs| move_detail_item(&app2, &st, abs as usize, false));
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_detail_row_remove(move |abs| remove_detail_item(&app2, &st, abs as usize));
        // ---- 弹窗 ----
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_modal_pick(move |idx| {
            let idx = idx as i32;
            let (kind, track) = {
                let s = st.borrow();
                (s.modal, s.picker_track)
            };
            if kind != 1 {
                return;
            }
            if idx < 0 {
                // 新建歌单后再加入
                close_modal(&app2, &st);
                open_prompt(
                    &app2,
                    &st,
                    4,
                    "新建歌单",
                    "创建后会把这首歌加进去",
                    "",
                    "创建并加入",
                    false,
                );
                st.borrow_mut().picker_track = track;
                return;
            }
            let pid = st.borrow().picker_ids.get(idx as usize).copied();
            let (Some(pid), Some(track)) = (pid, track) else {
                close_modal(&app2, &st);
                return;
            };
            let name = {
                let s = st.borrow();
                s.db.playlists().into_iter().find(|p| p.id == pid).map(|p| p.name).unwrap_or_default()
            };
            st.borrow().db.add_to_playlist(pid, track);
            flash_status(&app2, &format!("已加入歌单「{name}」"));
            dlog(&format!("PLAYLIST_ADD id={track} playlist={pid}"));
            close_modal(&app2, &st);
            if app2.get_route() == 3 {
                enter_route(&app2, &st, 3);
            }
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_modal_ok(move || {
            let (kind, text) = {
                let s = st.borrow();
                (s.modal, app2.get_modal_input().to_string())
            };
            let pid = detail_playlist(&st);
            let mut reload = false;
            match kind {
                2 => {
                    if let Some(pid) = pid {
                        let name = text.trim().to_string();
                        if name.is_empty() {
                            flash_status(&app2, "歌单名不能为空");
                            return;
                        }
                        st.borrow().db.rename_playlist(pid, &name);
                        app2.set_detail_title(name.clone().into());
                        dlog(&format!("PLAYLIST_RENAME id={pid} name={name}"));
                        reload = true;
                    }
                }
                3 => {
                    if let Some(pid) = pid {
                        st.borrow().db.set_playlist_desc(pid, text.trim());
                        dlog(&format!("PLAYLIST_DESC id={pid}"));
                        reload = true;
                    }
                }
                4 => {
                    let name = {
                        let t = text.trim().to_string();
                        if t.is_empty() {
                            let n = st.borrow().db.playlists().len() + 1;
                            format!("我的歌单 {n}")
                        } else {
                            t
                        }
                    };
                    let pid = st.borrow().db.create_playlist(&name);
                    let track = st.borrow().picker_track;
                    if let Some(track) = track {
                        st.borrow().db.add_to_playlist(pid, track);
                    }
                    flash_status(&app2, &format!("已新建歌单「{name}」"));
                    dlog(&format!("PLAYLIST_CREATE id={pid} name={name} track={track:?}"));
                    if let Some(track) = track {
                        dlog(&format!("PLAYLIST_ADD id={track} playlist={pid}"));
                    }
                    if app2.get_route() == 3 {
                        enter_route(&app2, &st, 3);
                    }
                    reload = track.is_none() && app2.get_route() == 8;
                }
                5 => {
                    if let Some(pid) = pid {
                        st.borrow().db.clear_playlist(pid);
                        dlog(&format!("PLAYLIST_CLEAR id={pid}"));
                        flash_status(&app2, "歌单已清空");
                        reload = true;
                    }
                }
                6 => {
                    if let Some(pid) = pid {
                        st.borrow().db.delete_playlist(pid);
                        dlog(&format!("PLAYLIST_DELETE id={pid}"));
                        flash_status(&app2, "歌单已删除");
                        close_modal(&app2, &st);
                        enter_route(&app2, &st, 3);
                        return;
                    }
                }
                7 => {
                    // 「清除数据」：先写标记再重启，真正删除放到下次启动（此时库文件已释放）
                    let dir = state_data_dir(&st);
                    if let Err(e) = std::fs::write(dir.join("clear.pending"), b"clear") {
                        flash_status(&app2, &format!("清除数据失败：{e}"));
                        close_modal(&app2, &st);
                        return;
                    }
                    dlog(&format!("CLEAR_DATA pending dir={}", dir.display()));
                    relaunch(&app2);
                    return;
                }
                _ => {}
            }
            if kind != 0 {
                close_modal(&app2, &st);
            }
            if reload {
                reload_playlist_detail(&app2, &st);
            }
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_modal_cancel(move || {
            let was = st.borrow().modal;
            close_modal(&app2, &st);
            dlog(&format!("MODAL_CANCEL kind={was}"));
        });
    }
    // ---- P8：标签编辑 / 在线歌词 / 在线封面 / 批量 ----
    {
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_tag_open_requested(move || {
            // 先取出 id 再分发：不能在 match 的 scrutinee 里持有 borrow，
            // 否则被调用的 open_tag_editor 内部 borrow_mut 会直接 panic（点「标签」即崩）
            let cur = st.borrow().current_id;
            match cur {
                Some(id) => open_tag_editor(&app2, &st, id),
                None => flash_status(&app2, "先在列表里点一首歌"),
            }
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_tag_save(move || {
            save_editor_fields(&app2, &st);
        });
        // ---- 标签页（route 9） ----
        // 标签匹配源改在设置页选，内存里只保存一个 0/1/2
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_tag_source_changed(move |i| {
            let v = i.clamp(TAG_SOURCE_AUTO, TAG_SOURCE_LRC);
            app2.set_tag_source(v);
            let _ = st.borrow().db.set_setting("tag.source", &v.to_string());
            dlog(&format!("TAG_SOURCE_SET v={v}"));
        });
        // 左栏标签项直接编辑：改动只进内存，点「保存」才写盘
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_tag_d_field_edited(move |i, text| {
            edit_tag_field(&app2, &st, i, text.to_string());
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_tag_match_requested(move || {
            start_tag_match(&app2, &st);
        });
        // 候选列表：单击选中，双击直接确定，或选中后点「确定」
        let app2 = app.clone_strong();
        app.on_tag_cand_picked(move |i| {
            app2.set_tag_cand_sel(i);
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_tag_cand_activated(move |i| {
            app2.set_tag_cand_sel(i);
            apply_tag_cand(&app2, &st, i);
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_tag_cand_confirmed(move || {
            let sel = app2.get_tag_cand_sel();
            apply_tag_cand(&app2, &st, sel);
        });
        let app2 = app.clone_strong();
        app.on_tag_cand_cancelled(move || {
            app2.set_tag_cand_open(false);
            app2.set_tag_page_status("已取消，没有改动".into());
            dlog("TAG_CANDS_CANCEL");
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_tag_save_requested(move || {
            start_tag_save(&app2, &st);
        });
        // 标签页内：歌词「编辑」进入独立的歌词编辑页（只做歌词，不碰其他标签）
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_tag_lyrics_edit_requested(move || {
            // 以左栏正在展示的曲目为准：切换排序 / 重新进页会清掉列表选中态，
            // 但左栏内容还在，这时仍应能编辑它，而不是点了没反应。
            let id = ({
                let s = st.borrow();
                s.tag_detail_id
            })
            .or_else(|| tag_selected_id(&app2, &st));
            let id = match id {
                Some(id) => id,
                None => {
                    app2.set_tag_page_status("先在列表里选一首歌".into());
                    flash_status(&app2, "先在右侧列表点选一首歌");
                    return;
                }
            };
            open_lyrics_editor(&app2, &st, id);
        });
        // ---- 独立歌词编辑页 ----
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_lyr_close(move || {
            app2.set_lyr_open(false);
            st.borrow_mut().lyr_edit_id = None;
            dlog("LYR_EDIT_CLOSE");
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_lyr_mode_changed(move |mode| {
            reload_lyrics_source(&app2, &st, mode);
        });
        let st = state.clone();
        app.on_lyr_line_text_edited(move |i, text| {
            let mut s = st.borrow_mut();
            if let Some(row) = s.lyr_edit_lines.get_mut(i.max(0) as usize) {
                row.1 = text.to_string();
            }
        });
        let st = state.clone();
        app.on_lyr_line_ts_edited(move |i, text| {
            let mut s = st.borrow_mut();
            if let Some(row) = s.lyr_edit_lines.get_mut(i.max(0) as usize) {
                row.0 = text.to_string();
            }
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_lyr_line_removed(move |i| {
            let lines = {
                let mut s = st.borrow_mut();
                let idx = i.max(0) as usize;
                if idx < s.lyr_edit_lines.len() {
                    s.lyr_edit_lines.remove(idx);
                }
                s.lyr_edit_lines.clone()
            };
            push_lyr_lines(&app2, &lines);
            app2.set_lyr_status(format!("已删除一行 · 现在 {} 行", lines.len()).into());
            dlog(&format!("LYR_EDIT_DEL i={i} n={}", lines.len()));
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_lyr_line_added(move || {
            let lines = {
                let mut s = st.borrow_mut();
                let ts = if s.lyr_edit_synced { "[00:00.00]" } else { "" };
                s.lyr_edit_lines.push((ts.to_string(), String::new()));
                s.lyr_edit_lines.clone()
            };
            push_lyr_lines(&app2, &lines);
            app2.set_lyr_status(format!("已添加一行 · 现在 {} 行", lines.len()).into());
            dlog(&format!("LYR_EDIT_ADD n={}", lines.len()));
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_lyr_save(move || {
            save_lyrics_page(&app2, &st);
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_tag_row_picked(move |i| {
            app2.set_list_sel(i);
            let id = tag_selected_id(&app2, &st);
            st.borrow_mut().tag_detail_id = id;
            if let Some(id) = id {
                load_tag_detail(&app2, &st, id);
            } else {
                clear_tag_detail(&app2);
            }
            dlog(&format!("TAG_ROW_PICK {i} id={:?}", id));
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_tag_batch_match_requested(move || {
            start_tag_batch_match(&app2, &st);
        });
        // 右侧列表勾选框：决定批量匹配范围（不影响保存）
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_tag_check_toggled(move |i| {
            toggle_tag_check(&app2, &st, i);
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_tag_check_all(move || {
            set_tag_check_all(&app2, &st, true);
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_tag_check_none(move || {
            set_tag_check_all(&app2, &st, false);
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_tag_check_all_toggled(move || {
            toggle_tag_check_all(&app2, &st);
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_tag_batch_cancel_requested(move || {
            let cancel = st.borrow().tag_batch_cancel.clone();
            if let Some(c) = cancel {
                c.store(true, Ordering::Relaxed);
                app2.set_tag_page_status("正在停止批量匹配…".into());
                dlog("TAG_BATCH_MATCH_CANCEL");
            }
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_tag_close(move || {
            app2.set_tag_open(false);
            st.borrow_mut().editing = None;
            dlog("TAG_CLOSE");
        });
        let app2 = app.clone_strong();
        app.on_tag_tab_changed(move |t| {
            app2.set_tag_tab(t.clamp(0, 2));
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_tag_lyrics_clear(move || {
            let Some(id) = writable_id(&app2, &st) else {
                return;
            };
            app2.set_tag_busy(true);
            app2.set_tag_status("正在清除歌词…".into());
            dlog(&format!("TAG_LYRICS_CLEAR id={id}"));
            spawn_write(
                &st,
                id,
                WriteOp::Lyrics { text: None, synced: false, sidecar: false },
                "内嵌歌词已清除",
            );
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_tag_cover_local(move || {
            let Some(id) = writable_id(&app2, &st) else {
                return;
            };
            let Some(p) = rfd::FileDialog::new()
                .set_title("选择封面图片")
                .add_filter("图片", &["jpg", "jpeg", "png", "webp"])
                .pick_file()
            else {
                return;
            };
            let Ok(raw) = std::fs::read(&p) else {
                app2.set_tag_status("读取图片失败".into());
                return;
            };
            app2.set_tag_busy(true);
            app2.set_tag_status("正在写回封面…".into());
            dlog(&format!("TAG_COVER_LOCAL id={id} path={}", p.display()));
            spawn_write(&st, id, WriteOp::Cover { bytes: Some(raw) }, "封面已替换");
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_tag_cover_clear(move || {
            let Some(id) = writable_id(&app2, &st) else {
                return;
            };
            app2.set_tag_busy(true);
            app2.set_tag_status("正在清除封面…".into());
            dlog(&format!("TAG_COVER_CLEAR id={id}"));
            spawn_write(&st, id, WriteOp::Cover { bytes: None }, "内嵌封面已清除");
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_tag_lyrics_online(move || {
            if !source_on(&st, "net.lrclib") {
                app2.set_tag_status("设置里的 LRCLIB 源已关闭".into());
                return;
            }
            let title = app2.get_tag_field_title().to_string();
            let artist = app2.get_tag_field_artist().to_string();
            let album = {
                let s = st.borrow();
                s.editing.and_then(|id| s.db.track(id)).map(|t| t.album).unwrap_or_default()
            };
            app2.set_lrc_q_title(title.clone().into());
            app2.set_lrc_q_artist(artist.clone().into());
            app2.set_lrc_items(ModelRc::from(Rc::new(VecModel::<LrcPickItem>::default())));
            app2.set_lrc_sel(-1);
            app2.set_lrc_preview("".into());
            app2.set_lrc_status("正在检索 LRCLIB…".into());
            app2.set_lrc_open(true);
            dlog(&format!("TAG_LRC_OPEN title={title} artist={artist}"));
            spawn_lrc_search(&st, title, artist, album);
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_tag_cover_online(move || {
            if !source_on(&st, "net.itunes") && !source_on(&st, "net.coverart") {
                app2.set_tag_status("在线封面源都已关闭（设置 → 在线歌词与封面源）".into());
                return;
            }
            let title = app2.get_tag_field_title().to_string();
            let artist = app2.get_tag_field_artist().to_string();
            app2.set_caa_q_title(title.clone().into());
            app2.set_caa_q_artist(artist.clone().into());
            app2.set_caa_items(ModelRc::from(Rc::new(VecModel::<CoverPickItem>::default())));
            app2.set_caa_sel(-1);
            app2.set_caa_status("正在检索封面（iTunes 优先，其次 Cover Art Archive）…".into());
            app2.set_caa_open(true);
            dlog(&format!("TAG_CAA_OPEN title={title} artist={artist}"));
            spawn_caa_search(&st, title, artist);
        });

        // ---- 在线歌词选择器 ----
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_lrc_search(move || {
            if !source_on(&st, "net.lrclib") {
                app2.set_lrc_status("设置里的 LRCLIB 源已关闭".into());
                return;
            }
            let title = app2.get_lrc_q_title().to_string();
            let artist = app2.get_lrc_q_artist().to_string();
            let album = {
                let s = st.borrow();
                s.editing.and_then(|id| s.db.track(id)).map(|t| t.album).unwrap_or_default()
            };
            app2.set_lrc_items(ModelRc::from(Rc::new(VecModel::<LrcPickItem>::default())));
            app2.set_lrc_sel(-1);
            app2.set_lrc_preview("".into());
            app2.set_lrc_status("正在检索 LRCLIB…".into());
            dlog(&format!("TAG_LRC_SEARCH_REQ title={title} artist={artist}"));
            spawn_lrc_search(&st, title, artist, album);
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_lrc_pick(move |i| {
            let i = i.max(0) as usize;
            let picked = {
                let s = st.borrow();
                s.lrc_hits.get(i).map(|h| {
                    (
                        h.title.clone(),
                        h.artist.clone(),
                        h.duration,
                        h.synced.clone(),
                        h.plain.clone(),
                    )
                })
            };
            let Some((title, artist, duration, synced, plain)) = picked else {
                return;
            };
            let (raw, sync) = match synced {
                Some(s) => (s, true),
                None => (plain, false),
            };
            app2.set_lrc_sel(i as i32);
            app2.set_lrc_preview(strip_lrc(&raw).into());
            app2.set_lrc_status(
                format!(
                    "已选：{title} · {} · {} · {}",
                    if artist.is_empty() { "未知艺术家" } else { &artist },
                    if duration > 0.0 { fmt_time(duration) } else { "--:--".to_string() },
                    if sync { "同步歌词" } else { "纯文本歌词" }
                )
                .into(),
            );
            dlog(&format!(
                "TAG_LRC_PICK i={i} title={title} artist={artist} dur={:.1} sync={sync}",
                duration
            ));
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_lrc_write(move || {
            let Some(id) = writable_id(&app2, &st) else {
                return;
            };
            let i = app2.get_lrc_sel();
            if i < 0 {
                return;
            }
            let picked = {
                let s = st.borrow();
                s.lrc_hits
                    .get(i as usize)
                    .map(|h| (h.synced.clone(), h.plain.clone()))
            };
            let Some((synced, plain)) = picked else {
                return;
            };
            let (text, is_synced) = match synced {
                Some(s) => (s, true),
                None => (plain, false),
            };
            if text.trim().is_empty() {
                app2.set_lrc_status("这条候选没有歌词内容".into());
                return;
            }
            let sidecar = app2.get_lrc_to_file();
            app2.set_lrc_open(false);
            app2.set_tag_busy(true);
            dlog(&format!(
                "TAG_LRC_WRITE id={id} sync={is_synced} sidecar={sidecar}"
            ));
            spawn_write(
                &st,
                id,
                WriteOp::Lyrics { text: Some(text), synced: is_synced, sidecar },
                "歌词已写回",
            );
        });
        let app2 = app.clone_strong();
        app.on_lrc_close(move || {
            app2.set_lrc_open(false);
            dlog("TAG_LRC_CLOSE");
        });

        // ---- 在线封面选择器 ----
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_caa_search(move || {
            if !source_on(&st, "net.coverart") {
                app2.set_caa_status("设置里的 Cover Art Archive 源已关闭".into());
                return;
            }
            let title = app2.get_caa_q_title().to_string();
            let artist = app2.get_caa_q_artist().to_string();
            app2.set_caa_items(ModelRc::from(Rc::new(VecModel::<CoverPickItem>::default())));
            app2.set_caa_sel(-1);
            app2.set_caa_status("正在检索 Cover Art Archive…".into());
            dlog(&format!("TAG_CAA_SEARCH_REQ title={title} artist={artist}"));
            spawn_caa_search(&st, title, artist);
        });
        let app2 = app.clone_strong();
        app.on_caa_pick(move |i| {
            if i >= 0 {
                app2.set_caa_sel(i);
            }
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_caa_write(move || {
            let Some(id) = writable_id(&app2, &st) else {
                return;
            };
            let i = app2.get_caa_sel();
            if i < 0 {
                return;
            }
            let hit = {
                let s = st.borrow();
                s.caa_hits.get(i as usize).map(|(h, _)| h.clone())
            };
            let Some(hit) = hit else {
                return;
            };
            let Some((path, backup, covers_dir, tx)) = write_ctx(&st, id) else {
                return;
            };
            app2.set_caa_open(false);
            app2.set_tag_busy(true);
            app2.set_tag_status("正在下载封面原图…".into());
            dlog(&format!("TAG_CAA_WRITE id={id} release={}", hit.release));
            std::thread::spawn(move || {
                let res = online::fetch_image(&hit.image)
                    .and_then(|raw| tagwrite::write_cover(&path, backup, Some(&raw)));
                let w = finish_written(id, &path, res, "封面已写回", &covers_dir);
                let _ = tx.send(MetaEvent::Written(Box::new(w)));
            });
        });
        let app2 = app.clone_strong();
        app.on_caa_close(move || {
            app2.set_caa_open(false);
            dlog("TAG_CAA_CLOSE");
        });

        // ---- 批量多选 / 匹配 ----
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_batch_mode_toggle(move || {
            let on = !st.borrow().select_mode;
            {
                let mut guard = st.borrow_mut();
                let s = &mut *guard;
                s.select_mode = on;
                if !on {
                    s.selected.clear();
                    if let Some(c) = s.batch_cancel.take() {
                        c.store(true, Ordering::Relaxed);
                    }
                }
                patch_selection(&mut s.list, &s.selected);
                patch_selection(&mut s.detail, &s.selected);
            }
            app2.set_select_mode(on);
            app2.set_sel_count(0);
            if !on {
                app2.set_batch_running(false);
                app2.set_batch_open(false);
            }
            dlog(&format!("TAG_SELECT_MODE {on}"));
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_batch_open_panel(move || {
            let n = st.borrow().selected.len();
            if n == 0 {
                app2.set_status_text("先勾选曲目".into());
                return;
            }
            app2.set_batch_status(format!("已勾选 {n} 首，点「开始匹配」").into());
            app2.set_batch_progress(0.0);
            app2.set_batch_open(true);
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_batch_start(move || {
            if !source_on(&st, "net.lrclib") {
                app2.set_batch_status("设置里的 LRCLIB 源已关闭".into());
                return;
            }
            start_batch(&app2, &st);
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_batch_cancel(move || {
            let cancel = st.borrow_mut().batch_cancel.take();
            if let Some(c) = cancel {
                c.store(true, Ordering::Relaxed);
                app2.set_batch_status("正在停止…".into());
                dlog("TAG_BATCH_CANCEL");
            }
        });
        let app2 = app.clone_strong();
        app.on_batch_close(move || {
            if app2.get_batch_running() {
                return;
            }
            app2.set_batch_open(false);
        });
    }
    {
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_toggle_play(move || {
            do_toggle_play(&app2, &st);
        });
    }
    {
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_next_requested(move || {
            do_next(&app2, &st);
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_prev_requested(move || {
            do_prev(&app2, &st);
        });
    }
    {
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_toggle_shuffle(move || {
            let on = {
                let mut s = st.borrow_mut();
                let on = !s.queue.shuffle;
                s.queue.set_shuffle(on);
                s.db.set_setting("session.shuffle", if on { "1" } else { "0" });
                on
            };
            app2.set_shuffle_on(on);
            dlog(&format!("QUEUE_SHUFFLE {on}"));
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_cycle_repeat(move || {
            let code = {
                let mut s = st.borrow_mut();
                let code = match s.queue.repeat {
                    queue::Repeat::Off => 1,
                    queue::Repeat::All => 2,
                    queue::Repeat::One => 0,
                };
                s.queue.repeat = queue::Repeat::from_code(code);
                s.db.set_setting("session.repeat", &code.to_string());
                code
            };
            app2.set_repeat_mode(code);
            dlog(&format!("QUEUE_REPEAT {code}"));
        });
    }
    // 播放模式合并按钮：单曲循环 → 列表循环 → 随机 → 单曲循环
    {
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_cycle_play_mode(move || {
            let (repeat, shuffle) = {
                let mut s = st.borrow_mut();
                let mode = if s.queue.shuffle {
                    2
                } else if s.queue.repeat == queue::Repeat::One {
                    0
                } else {
                    1
                };
                let next = (mode + 1) % 3;
                s.queue.set_shuffle(next == 2);
                s.queue.repeat = if next == 0 {
                    queue::Repeat::One
                } else {
                    queue::Repeat::All
                };
                s.db.set_setting("session.repeat", &s.queue.repeat.code().to_string());
                s.db.set_setting("session.shuffle", if next == 2 { "1" } else { "0" });
                (s.queue.repeat.code(), next == 2)
            };
            app2.set_repeat_mode(repeat);
            app2.set_shuffle_on(shuffle);
            app2.set_queue_open(false);
            dlog(&format!("PLAY_MODE repeat={repeat} shuffle={shuffle}"));
        });
    }
    // 音量图标：静音 / 恢复到静音前的音量
    {
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_toggle_mute(move || {
            let mut s = st.borrow_mut();
            let cur = app2.get_volume();
            if cur > 0.001 {
                s.vol_before_mute = Some(cur);
                if let Some(e) = s.engine.as_ref() {
                    e.set_volume(0.0);
                }
                app2.set_volume(0.0);
                app2.set_muted(true);
                dlog(&format!("VOLUME mute from={cur:.2}"));
            } else {
                let v = s.vol_before_mute.unwrap_or(0.8).clamp(0.05, 1.0);
                if let Some(e) = s.engine.as_ref() {
                    e.set_volume(v);
                }
                app2.set_volume(v);
                app2.set_muted(false);
                dlog(&format!("VOLUME unmute to={v:.2}"));
            }
        });
    }
    // 播放队列浮层
    {
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_queue_toggle(move || {
            let open = !app2.get_queue_open();
            app2.set_queue_open(open);
            if open {
                app2.set_queue_scroll(0.0);
                refresh_queue(&app2, &st);
            }
            dlog(&format!("QUEUE_PANEL open={open}"));
        });
    }
    {
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_queue_play(move |i| {
            let id = {
                let mut s = st.borrow_mut();
                s.queue.jump_to_index(i.max(0) as usize)
            };
            if let Some(id) = id {
                play_track(&app2, &st, id, 0.0, true);
                refresh_queue(&app2, &st);
            }
        });
    }
    {
        let st = state.clone();
        let app2 = app.clone_strong();
        app.on_queue_locate(move || {
            let (pos, n) = {
                let s = st.borrow();
                (s.queue.current_pos(), s.queue.order_ids().len())
            };
            if n == 0 || pos >= n {
                dlog(&format!("QUEUE_LOCATE none pos={pos} n={n}"));
                flash_status(&app2, "当前没有正在播放的曲目");
                return;
            }
            // 面板高 = 窗口高 - 88 底栏 - 164 面板偏移；列表视口再减 56（头部 46 + 底部 10）；行高 46
            let scale = app2.window().scale_factor();
            let win_h = app2.window().size().height as f32 / scale;
            let viewport = (win_h - 308.0).max(120.0);
            let content = n as f32 * 46.0;
            let max = (content - viewport).max(0.0);
            let y = -(pos as f32 * 46.0 - 140.0).clamp(0.0, max);
            app2.set_queue_scroll(y);
            let title = {
                let s = st.borrow();
                s.queue
                    .current()
                    .and_then(|id| s.db.track(id))
                    .map(|t| t.title.clone())
                    .unwrap_or_default()
            };
            dlog(&format!(
                "QUEUE_LOCATE pos={pos} n={n} y={y:.0} max={max:.0}"
            ));
            flash_status(&app2, &format!("已定位到队列第 {} 首《{title}》", pos + 1));
        });
    }
    {
        let st = state.clone();
        let app2 = app.clone_strong();
        app.on_seek_requested(move |ratio| {
            let ratio = ratio.clamp(0.0, 1.0);
            // 先收起拖拽态：位置改由下面的乐观值接管，避免闪回旧位置
            app2.set_drag_ratio(-1.0);
            let mut s = st.borrow_mut();
            let (Some(engine), Some(_)) = (s.engine.as_ref(), s.current_id) else {
                return;
            };
            let dur = s.cur_duration;
            if dur <= 0.0 {
                app2.set_position(ratio);
                return;
            }
            let target = (ratio as f64) * dur;
            if (target - engine.position_secs()).abs() > 1.0 {
                engine.seek(target);
                dlog(&format!("UI_SEEK target={target:.1}s"));
            }
            // 锁定一帧以上的显示位置，等引擎位置真正追上目标后再交还
            s.seek_hold = Some((ratio, Instant::now()));
            app2.set_position(ratio);
            app2.set_position_text(fmt_time(target).into());
        });
    }
    {
        let st = state.clone();
        let app2 = app.clone_strong();
        app.on_cover_mode_toggled(move || {
            let mode = {
                let mut s = st.borrow_mut();
                s.cover_mode = if s.cover_mode == 0 { 1 } else { 0 };
                s.cover_mode
            };
            app2.set_cover_mode(mode);
            let db = st.borrow().db.clone();
            db.set_setting("now.cover_mode", &mode.to_string());
            dlog(&format!("COVER_MODE mode={mode}"));
        });
    }
    {
        let st = state.clone();
        let app2 = app.clone_strong();
        app.on_lyric_scrolled(move || {
            st.borrow_mut().lyric_free_at = Some(Instant::now());
            app2.set_lyric_free(true);
            dlog("LYRIC_SCROLL");
        });
    }
    {
        let st = state.clone();
        let app2 = app.clone_strong();
        app.on_lyric_seek(move |t| {
            if t < 0.0 {
                return;
            }
            let s = st.borrow();
            let Some(engine) = s.engine.as_ref() else {
                return;
            };
            engine.seek(t as f64);
            if engine.is_paused() {
                engine.set_paused(false);
                app2.set_is_playing(true);
            }
            dlog(&format!("UI_LYRIC_SEEK target={t:.2}s"));
        });
    }
    {
        let st = state.clone();
        let app2 = app.clone_strong();
        app.on_now_back(move || {
            let origin = st.borrow().now_origin;
            dlog(&format!("UI_NOW_BACK route={origin}"));
            nav_to(&app2, &st, origin);
        });
    }
    {
        let st = state.clone();
        let app2 = app.clone_strong();
        app.on_volume_changed(move |v| {
            // 必须回写 UI 的 volume：滑条的打点位置与百分比都读这个值，
            // 只改引擎会让拖动看起来「完全没反应」。
            let v = v.clamp(0.0, 1.0);
            app2.set_volume(v);
            {
                let engine = st.borrow().engine.as_ref().map(|e| e.clone());
                if let Some(engine) = engine {
                    engine.set_volume(v);
                }
            }
            // 拖动滑条离开 0 就解除静音标记
            if v > 0.001 && app2.get_muted() {
                app2.set_muted(false);
            }
        });
    }
    {
        let app2 = app.clone_strong();
        let st = state.clone();
        let fstats = frames.clone();
        app.on_scroll_test_requested(move || {
            {
                let mut s = st.borrow_mut();
                s.scroll_test_until = Some(Instant::now() + Duration::from_secs(12));
                s.scroll_dir = 1.0;
                s.frame_from = fstats.lock().unwrap().intervals.len();
                s.slow_from = fstats.lock().unwrap().slow.len();
                s.peak_ws = 0.0;
                s.peak_pv = 0.0;
            }
            dlog("SCROLLTEST_START");
            app2.set_status_text("滚动压测中（12s）".into());
        });
    }
    {
        let app2 = app.clone_strong();
        app.on_toggle_perf(move || {
            let v = !app2.get_show_perf();
            app2.set_show_perf(v);
        });
    }
    {
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_route_changed(move |r| {
            dlog(&format!("UI_ROUTE {r}"));
            nav_to(&app2, &st, r);
        });
    }

    // ---- 列表排序：每个列表独立记忆，落库 settings ----
    {
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_sort_changed(move |pos| {
            let route = app2.get_route();
            let idx = sort_idx(route);
            let value = sort_options(idx)
                .get(pos.max(0) as usize)
                .map(|(_, v)| *v)
                .unwrap_or(0);
            // 换排序键时方向回到该键的默认值（时间/次数类默认最新在前）
            let desc = db::sort_default_desc(value);
            {
                let db = st.borrow().db.clone();
                db.set_setting(&format!("sort.{}", SORT_KEYS[idx]), &value.to_string());
                db.set_setting(&format!("sortdir.{}", SORT_KEYS[idx]), if desc { "1" } else { "0" });
                let mut s = st.borrow_mut();
                s.sorts[idx] = value;
                s.sort_desc[idx] = desc;
            }
            dlog(&format!("SORT_CHANGED route={route} list={idx} value={value} desc={desc}"));
            // 标签页左栏保留当前曲目，但行高亮跟着下标走会指错行：清掉高亮
            if route == 9 {
                app2.set_list_sel(-1);
            }
            sync_sort_ui(&app2, &st, route);
            reload_list_for_sort(&app2, &st, route);
        });
    }

    // ---- 排序方向：正序/逆序独立落库 ----
    {
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_sort_dir_toggled(move || {
            let route = app2.get_route();
            let idx = sort_idx(route);
            let desc = {
                let mut s = st.borrow_mut();
                s.sort_desc[idx] = !s.sort_desc[idx];
                s.sort_desc[idx]
            };
            {
                let db = st.borrow().db.clone();
                db.set_setting(&format!("sortdir.{}", SORT_KEYS[idx]), if desc { "1" } else { "0" });
            }
            dlog(&format!("SORT_DIR route={route} list={idx} desc={desc}"));
            if route == 9 {
                app2.set_list_sel(-1);
            }
            sync_sort_ui(&app2, &st, route);
            reload_list_for_sort(&app2, &st, route);
        });
    }

    // ---- 音乐统计：周/月/年粒度切换、点击 Top 榜播放 ----
    {
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_heat_gran_changed(move |gran| {
            st.borrow_mut().stats_gran = gran.clamp(0, 2);
            sync_stats(&app2, &st);
        });
    }
    // 热力图翻页：dir = +1 往前一期（更早）/ -1 往后一期（不越过本期，最多回溯 3 年）
    {
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_heat_page(move |dir| {
            {
                let mut s = st.borrow_mut();
                let gran = s.stats_gran.clamp(0, 2);
                let max = heat_max_back(gran);
                s.stats_back[gran as usize] = (s.stats_back[gran as usize] + dir).clamp(0, max);
            }
            sync_stats(&app2, &st);
        });
    }
    // 热力图「定位」：回到今日所在的周 / 月 / 年
    {
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_heat_today(move || {
            {
                let mut s = st.borrow_mut();
                let gran = s.stats_gran.clamp(0, 2) as usize;
                s.stats_back[gran] = 0;
            }
            sync_stats(&app2, &st);
        });
    }
    // 周视图起始日切换：0 周日 / 1 周一
    {
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_heat_week_start_changed(move |ws| {
            st.borrow_mut().stats_week_start = ws.clamp(0, 1);
            sync_stats(&app2, &st);
        });
    }
    {
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_stat_top_clicked(move |i| {
            let tops = st.borrow().db.top_tracks(10);
            let Some(t) = tops.get(i.max(0) as usize) else {
                return;
            };
            let id = t.id;
            let ids: Vec<i64> = tops.iter().map(|x| x.id).collect();
            if ids.len() > 1 {
                st.borrow_mut().queue.sync_ids(ids);
            }
            play_track(&app2, &st, id, 0.0, true);
        });
    }

    // ---- P7：迷你窗 / 设置页 ----
    {
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_mini_toggle(move || {
            toggle_mini(&app2, &st);
        });
    }
    // ---- 自绘标题栏：拖动 ----
    // 只有指针真的移动超过阈值（在 Slint 侧判断）才发起系统拖拽。
    // 按下即发 WM_NCLBUTTONDOWN(HTCAPTION) 会把普通单击变成「标题栏按下」：
    // 点击被吞掉，同一位置的第二次按下还会被系统当作双击标题栏而最大化。
    // 双击顶栏因此不再最大化，窗口按钮仍是唯一的最大化入口。
    {
        app.on_window_drag(move || {
            shell::drag_window();
        });
    }
    // ---- 自绘标题栏：系统最小化（迷你模式是另一个按钮） ----
    {
        app.on_window_minimize(move || {
            dlog("WIN_MINIMIZE");
            shell::minimize_main();
        });
    }
    // ---- 自绘标题栏：关闭（按设置走托盘/退出） ----
    {
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_window_close(move || {
            let tray = st.borrow().close_tray;
            dlog(&format!("WIN_CLOSE tray={tray}"));
            if tray {
                let _ = app2.hide();
            } else {
                let _ = slint::quit_event_loop();
            }
        });
    }
    // ---- 沉浸模式：隐藏顶栏底栏 + 最大化，Esc 退出 ----
    {
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_immersive_toggle(move || {
            let on = {
                let mut s = st.borrow_mut();
                s.immersive = !s.immersive;
                s.immersive
            };
            app2.set_immersive(on);
            if on {
                if !shell::is_maximized() {
                    shell::toggle_maximize();
                }
            } else if shell::is_maximized() {
                shell::toggle_maximize();
            }
            dlog(&format!("IMMERSIVE on={on}"));
        });
    }
    // ---- 定位：把当前播放曲目滚到视野内 ----
    {
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_locate_requested(move || {
            locate_current(&app2, &st);
        });
    }
    {
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_settings_add_root(move || {
            if let Some(d) = rfd::FileDialog::new()
                .set_title("添加曲库目录")
                .pick_folder()
            {
                let path = d.to_string_lossy().to_string();
                st.borrow().db.add_root(&path);
                dlog(&format!("ROOT_ADD {path}"));
                sync_roots(&app2, &st);
                start_scan(&app2, &st);
            }
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_settings_remove_root(move |idx| {
            let idx = idx.max(0) as usize;
            let path = st.borrow().db.roots().get(idx).cloned();
            if let Some(path) = path {
                st.borrow().db.remove_root(&path);
                dlog(&format!("ROOT_REMOVE {path}"));
                sync_roots(&app2, &st);
                start_scan(&app2, &st);
            }
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_settings_rescan(move || {
            dlog("ROOT_RESCAN");
            start_scan(&app2, &st);
        });
        // 设置页：更改数据目录（复制现有库与封面缓存，重启生效）
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_settings_pick_data_dir(move || {
            let cur = state_data_dir(&st);
            let picked = rfd::FileDialog::new()
                .set_title("选择数据目录")
                .set_directory(&cur)
                .pick_folder();
            let Some(d) = picked else { return };
            match move_data_dir(&cur, &d) {
                Ok(()) => {
                    flash_status(
                        &app2,
                        &format!("数据目录已改为 {}，重启后生效", d.display()),
                    );
                    app2.set_cfg_data_dir(d.display().to_string().into());
                    dlog(&format!("DATA_DIR_SET {}", d.display()));
                }
                Err(e) => {
                    flash_status(&app2, &format!("更改数据目录失败：{e}"));
                    dlog(&format!("DATA_DIR_SET_FAIL {e}"));
                }
            }
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_settings_clear_data(move || {
            open_confirm(
                &app2,
                &st,
                7,
                "清除所有应用数据？",
                "将删除：曲库索引（library.db）、封面缓存、播放统计与历史、收藏、歌单、曲库目录列表、全部设置。\n磁盘上的音乐文件不会被删除或修改。\n清除后应用会自动重启为空库，需要重新添加曲库目录。",
                "确认清除",
            );
            dlog("CLEAR_DATA confirm-open");
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_settings_toggle(move |key| {
            let key = key.to_string();
            let (value, on) = {
                let s = st.borrow();
                let cur = match key.as_str() {
                    "lrclib" => s.db.setting("net.lrclib").map(|v| v != "0").unwrap_or(true),
                    "itunes" => s.db.setting("net.itunes").map(|v| v != "0").unwrap_or(true),
                    "coverart" => s.db.setting("net.coverart").map(|v| v != "0").unwrap_or(true),
                    "exp" => s.db.setting("net.exp").map(|v| v == "1").unwrap_or(false),
                    "tagbackup" => s.db.setting("tag.backup").map(|v| v != "0").unwrap_or(true),
                    "autoplay" => s.db.setting("play.autoplay").map(|v| v == "1").unwrap_or(false),
                    _ => return,
                };
                let on = !cur;
                let db_key = match key.as_str() {
                    "lrclib" => "net.lrclib",
                    "itunes" => "net.itunes",
                    "coverart" => "net.coverart",
                    "exp" => "net.exp",
                    "autoplay" => "play.autoplay",
                    _ => "tag.backup",
                };
                s.db.set_setting(db_key, if on { "1" } else { "0" });
                (db_key.to_string(), on)
            };
            match key.as_str() {
                "lrclib" => app2.set_cfg_lrclib(on),
                "coverart" => app2.set_cfg_coverart(on),
                "itunes" => app2.set_cfg_itunes(on),
                "exp" => app2.set_cfg_exp_source(on),
                "autoplay" => app2.set_cfg_autoplay(on),
                _ => app2.set_cfg_tag_backup(on),
            }
            dlog(&format!("SETTING {value}={}", if on { 1 } else { 0 }));
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_settings_theme(move |theme| {
            let theme = theme.clamp(0, 2);
            st.borrow().db.set_setting("ui.theme", &theme.to_string());
            app2.set_cfg_theme(theme);
            // 系统外框/边框色同步换，浅色下不再留深色边
            shell::set_window_frame(theme == 2);
            dlog(&format!("SETTING theme={theme}"));
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_settings_stat_pct(move |pct| {
            // 统计口径：只在这些档位里取值，默认 90%
            let pct = match pct {
                80 | 85 | 90 | 95 | 100 => pct,
                _ => 90,
            };
            {
                let mut s = st.borrow_mut();
                s.db.set_setting("stat.pct", &pct.to_string());
                s.stats_pct = pct;
            }
            app2.set_cfg_stat_pct(pct);
            // 立即生效：两张「听完 N%」卡片与左侧「已播放 N 首」
            sync_stats(&app2, &st);
            sync_nav(&app2, &st);
            dlog(&format!("SETTING stat.pct={pct}"));
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_settings_opacity(move |v| {
            let v = v.clamp(0.4, 1.0);
            st.borrow().db.set_setting("ui.opacity", &format!("{v:.2}"));
            st.borrow_mut().opacity = v;
            app2.set_cfg_opacity(v);
            shell::set_opacity(v);
            dlog(&format!("SETTING opacity={v:.2}"));
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_settings_lyr_font(move |v| {
            let v = v.clamp(14.0, 26.0).round();
            st.borrow().db.set_setting("lyr.font", &format!("{v:.0}"));
            app2.set_cfg_lyr_font(v);
            dlog(&format!("SETTING lyr.font={v:.0}"));
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_settings_lyr_gap(move |v| {
            let v = v.clamp(40.0, 90.0).round();
            st.borrow().db.set_setting("lyr.gap", &format!("{v:.0}"));
            app2.set_cfg_lyr_gap(v);
            dlog(&format!("SETTING lyr.gap={v:.0}"));
        });
        let app2 = app.clone_strong();
        let st = state.clone();
        app.on_settings_close_mode(move |to_tray| {
            st.borrow().db.set_setting("ui.close_tray", if to_tray { "1" } else { "0" });
            st.borrow_mut().close_tray = to_tray;
            app2.set_cfg_close_tray(to_tray);
            dlog(&format!("SETTING close_tray={} ", if to_tray { 1 } else { 0 }));
        });
    }

    // ---- 滚动压测驱动（60Hz 步进） ----
    let scroll_timer = Timer::default();
    {
        let app2 = app.clone_strong();
        let st = state.clone();
        let fstats = frames.clone();
        scroll_timer.start(TimerMode::Repeated, Duration::from_millis(16), move || {
            let mut s = st.borrow_mut();
            let Some(until) = s.scroll_test_until else { return };
            s.scroll_tick = s.scroll_tick.wrapping_add(1);
            // Flickable 的 content-y 只能是 [-max, 0]（向下滚动为负）
            let max = (s.total as f32 * CELL_H - 380.0).max(0.0);
            let mut y = app2.get_scroll_library() - s.scroll_dir * 40.0;
            if y <= -max {
                y = -max;
                s.scroll_dir = -1.0;
            } else if y >= 0.0 {
                y = 0.0;
                s.scroll_dir = 1.0;
            }
            app2.set_scroll_library(y);
            if s.scroll_tick % 120 == 0 {
                dlog(&format!(
                    "SCROLL_POS tick={} y={:.0} max={max:.0} win_start={} win_rows={} backlog={}",
                    s.scroll_tick,
                    -y,
                    s.list.start,
                    s.list.rows.len(),
                    s.cover_backlog.len()
                ));
            }
            // 快滚中段的专用口径快照：commit 冲高时到底涨在哪个桶
            if s.scroll_tick == 300 {
                drop(s);
                let (ws, pv) = mem_mb();
                dlog(&format!("SCROLL_MID ws={ws:.1}MB pws={pv:.1}MB"));
                log_mem_detail("SCROLL_MID");
                return;
            }
            if Instant::now() >= until {
                s.scroll_test_until = None;
                let from = s.frame_from;
                let (fps, p99, jank, n) = fstats.lock().unwrap().stats_since(from);
                let sfrom = s.slow_from;
                let (ws, pv) = mem_mb();
                drop(s);
                app2.set_status_text("滚动压测结束".into());
                dlog(&format!(
                    "SCROLLTEST_END frames={n} fps={fps:.1} p99={p99:.1}ms jank={jank} ws={ws:.1}MB pws={pv:.1}MB"
                ));
                log_mem_detail("SCROLL_END");
                let slow = {
                    let f = fstats.lock().unwrap();
                    let from = sfrom.min(f.slow.len());
                    f.slow[from..].iter().map(|(t, d)| format!("{t:.0}/{d:.0}")).collect::<Vec<_>>()
                };
                dlog(&format!("SLOW_FRAMES {slow:?}"));
            }
        });
    }

    // ---- 自动测量驱动（250ms） ----
    let auto_timer = Timer::default();
    {
        let app2 = app.clone_strong();
        let st = state.clone();
        let fstats = frames.clone();
        auto_timer.start(TimerMode::Repeated, Duration::from_millis(250), move || {
            if st.borrow().auto.is_none() {
                return;
            }
            {
                let mut s = st.borrow_mut();
                let (ws, pv) = mem_mb();
                s.peak_ws = s.peak_ws.max(ws);
                s.peak_pv = s.peak_pv.max(pv);
            }

            let due: Vec<AutoAct> = {
                let ready = {
                    let s = st.borrow();
                    s.lib_rx.is_none() && s.total > 0
                };
                let mut s = st.borrow_mut();
                let mut out = Vec::new();
                if let Some(ap) = s.auto.as_mut() {
                    if ap.start.is_none() {
                        if ready {
                            ap.start = Some(Instant::now());
                        }
                    } else {
                        let el = ap.start.unwrap().elapsed().as_secs_f32();
                        while ap.next < ap.schedule.len() && ap.schedule[ap.next].0 <= el {
                            out.push(ap.schedule[ap.next].1.clone());
                            ap.next += 1;
                        }
                        if ap.mem_every > 0.0 && el >= ap.next_mem {
                            out.push(AutoAct::Log("MEM"));
                            ap.next_mem += ap.mem_every;
                        }
                    }
                }
                out
            };

            for act in due {
                match act {
                    AutoAct::Play(i) => play_abs(&app2, &st, i),
                    AutoAct::Next => {
                        let id = {
                            let mut s = st.borrow_mut();
                            if s.queue.len() == 0 {
                                None
                            } else {
                                s.queue.next(false)
                            }
                        };
                        if let Some(id) = id {
                            dlog(&format!("QUEUE_NEXT id={id}"));
                            play_track(&app2, &st, id, 0.0, true);
                        }
                    }
                    AutoAct::SetShuffle(on) => {
                        {
                            let mut s = st.borrow_mut();
                            s.queue.set_shuffle(on);
                            s.db.set_setting("session.shuffle", if on { "1" } else { "0" });
                        }
                        app2.set_shuffle_on(on);
                        dlog(&format!("QUEUE_SHUFFLE {on}"));
                    }
                    AutoAct::SetRepeat(code) => {
                        {
                            let mut s = st.borrow_mut();
                            s.queue.repeat = queue::Repeat::from_code(code);
                            s.db.set_setting("session.repeat", &code.to_string());
                        }
                        app2.set_repeat_mode(code);
                        dlog(&format!("QUEUE_REPEAT {code}"));
                    }
                    AutoAct::ScrollTest => {
                        {
                            let mut s = st.borrow_mut();
                            s.scroll_test_until = Some(Instant::now() + Duration::from_secs(12));
                            s.scroll_dir = 1.0;
                            s.frame_from = fstats.lock().unwrap().intervals.len();
                s.slow_from = fstats.lock().unwrap().slow.len();
                            s.peak_ws = 0.0;
                            s.peak_pv = 0.0;
                        }
                        dlog("SCROLLTEST_START");
                        app2.set_status_text("滚动压测中（12s）".into());
                    }
                    AutoAct::Route(i) => {
                        nav_to(&app2, &st, i);
                        dlog(&format!("ROUTE {i}"));
                    }
                    AutoAct::FrameMark => {
                        let f = fstats.lock().unwrap();
                        let mut s = st.borrow_mut();
                        s.frame_from = f.intervals.len();
                        s.slow_from = f.slow.len();
                        drop(f);
                        drop(s);
                        dlog("FRAME_MARK");
                    }
                    AutoAct::FrameReport(label) => {
                        let (from, sfrom) = {
                            let s = st.borrow();
                            (s.frame_from, s.slow_from)
                        };
                        let (fps, p99, jank, n) = fstats.lock().unwrap().stats_since(from);
                        let (r99, rmax) = fstats.lock().unwrap().render_stats_since(from);
                        let p99a = fstats.lock().unwrap().active_p99_since(from);
                        let slow = {
                            let f = fstats.lock().unwrap();
                            let from = sfrom.min(f.slow.len());
                            f.slow[from..].iter().map(|(t, d)| format!("{t:.0}/{d:.0}")).collect::<Vec<_>>()
                        };
                        dlog(&format!(
                            "FRAMES {label} frames={n} fps={fps:.1} p99={p99:.1}ms p99_active={p99a:.1}ms jank={jank} render99={r99:.1}ms render_max={rmax:.1}ms"
                        ));
                        dlog(&format!("SLOW_FRAMES {slow:?}"));
                    }
                    AutoAct::Log(label) => {
                        let (ws, pv) = mem_mb();
                        let (pos, under, rate, cur, total, cov) = {
                            let s = st.borrow();
                            let (pos, under, rate) = match s.engine.as_ref() {
                                Some(e) => (e.position_secs(), e.underruns(), e.out_rate()),
                                None => (0.0, 0, 0),
                            };
                            let (cn, cb) = s.covers.stats();
                            (
                                pos,
                                under,
                                rate,
                                s.current_idx.map(|i| i as i32).unwrap_or(-1),
                                s.total,
                                format!("{cn}/{}KB", cb / 1024),
                            )
                        };
                        let (peak_ws, peak_pv, cpu) = {
                            let s = st.borrow();
                            (s.peak_ws, s.peak_pv, cpu_percent(s.cpu_base, s.boot_at))
                        };
                        dlog(&format!(
                            "{label} tracks={total} idx={cur} pos={pos:.1}s underrun={under} out={rate}Hz cover_lru={cov} ws={ws:.1}MB pws={pv:.1}MB peak_ws={peak_ws:.1}MB peak_pws={peak_pv:.1}MB cpu={cpu:.1}%"
                        ));
                        if label.starts_with("LONG") || label.starts_with("ROUTE") {
                            log_mem_detail(label);
                        }
                    }
                    AutoAct::Exit => {
                        let (ws, pv) = mem_mb();
                        dlog(&format!("AUTO_EXIT ws={ws:.1}MB pws={pv:.1}MB"));
                        save_vinyl(&st);
                        // 走正常退出，让 SQLite 关连接并 checkpoint WAL
                        let _ = slint::quit_event_loop();
                    }
                }
            }
        });
    }

    // ---- 窗口同步（60ms）：按滚动位置重设可见窗口 ----
    let win_timer = Timer::default();
    {
        let app2 = app.clone_strong();
        let st = state.clone();
        win_timer.start(TimerMode::Repeated, Duration::from_millis(60), move || {
            if app2.get_route() <= 5 || app2.get_route() == 9 {
                sync_browse(&app2, &st);
                // 窗口搬移时未立即写的缓冲行，在切页揭幕结束后分批补齐（每 tick 6 行）；
                // 过渡期间不补，避免把工作塞进正在做淡出的帧里。
                let mut s = st.borrow_mut();
                if s.nav_phase == 0 {
                    let AppState { list, current_id, covers, selected, .. } = &mut *s;
                    flush_rows(list, *current_id, covers, selected, 6);
                }
            } else if app2.get_route() == 8 {
                sync_detail(&app2, &st);
                let mut s = st.borrow_mut();
                if s.nav_phase == 0 {
                    let AppState { detail, current_id, covers, selected, .. } = &mut *s;
                    flush_rows(detail, *current_id, covers, selected, 6);
                }
            }
        });
    }

    // ---- UI 轮询（100ms） ----
    let ui_timer = Timer::default();
    {
        let app2 = app.clone_strong();
        let st = state.clone();
        ui_timer.start(TimerMode::Repeated, Duration::from_millis(100), move || {
            let t0 = Instant::now();
            drain_lib(&app2, &st);
            let t1 = t0.elapsed().as_secs_f32() * 1000.0;
            drain_covers(&app2, &st);
            drain_meta(&app2, &st);
            let t2 = t0.elapsed().as_secs_f32() * 1000.0;
            drain_audio(&app2, &st);
            update_position(&app2, &st);
            tick_lyric_follow(&app2, &st);
            account_play_time(&st);
            save_session_periodic(&app2, &st);
            let t3 = t0.elapsed().as_secs_f32() * 1000.0;
            if t3 > 20.0 && st.borrow().auto.is_some() {
                dlog(&format!("UI_TICK lib={t1:.1} cov={:.1} rest={:.1}ms", t2 - t1, t3 - t2));
            }
        });
    }

    // ---- 黑胶旋转（33ms，仅“正在播放页 + 正在播放”时推进） ----
    let vinyl_timer = Timer::default();
    {
        let app2 = app.clone_strong();
        let st = state.clone();
        vinyl_timer.start(TimerMode::Repeated, Duration::from_millis(33), move || {
            let (angle, advanced, save) = {
                let mut s = st.borrow_mut();
                let now = Instant::now();
                // dt 上限 0.1s：窗口挂起后恢复不会一次性转过几十圈
                let dt = (now - s.vinyl_last).as_secs_f32().min(0.1);
                s.vinyl_last = now;
                let playing =
                    s.current_id.is_some() && s.engine.as_ref().is_some_and(|e| !e.is_paused());
                let mut advanced = false;
                if app2.get_route() == 6 && playing {
                    // 用户偏好偏慢的观感：26°/s ≈ 13.8s 一圈（原 33⅓ rpm = 200°/s 显快）
                    s.vinyl_angle = (s.vinyl_angle + VINYL_DEG_PER_SEC * dt).rem_euclid(360.0);
                    s.vinyl_dirty = true;
                    advanced = true;
                }
                let mut save = false;
                if s.vinyl_dirty && s.vinyl_saved_at.elapsed() >= Duration::from_secs(3) {
                    s.vinyl_saved_at = now;
                    s.vinyl_dirty = false;
                    save = true;
                }
                if s.vinyl_was_playing != playing {
                    s.vinyl_was_playing = playing;
                    dlog(&format!(
                        "VINYL_STATE route={} playing={} angle={:.1}",
                        app2.get_route(),
                        playing,
                        s.vinyl_angle
                    ));
                }
                (s.vinyl_angle, advanced, save)
            };
            if save {
                let s = st.borrow();
                s.db.set_setting("vinyl.angle", &format!("{angle:.1}"));
            }
            if advanced {
                app2.set_vinyl_angle(angle);
            }
        });
    }

    // ---- 切页遮罩驱动（16ms，仅过渡期间工作） ----
    // 遮盖 90ms / 揭幕 260ms，按真实 dt 推进并做 ease-out；遮盖到 85% 时预取目标路由数据。
    let nav_timer = Timer::default();
    {
        let app2 = app.clone_strong();
        let st = state.clone();
        nav_timer.start(TimerMode::Repeated, Duration::from_millis(16), move || {
            let (phase, veil, landed, stage_for) = {
                let mut s = st.borrow_mut();
                if s.nav_phase == 0 {
                    return;
                }
                let now = Instant::now();
                // 用真实经过时间推进（不设小的上限），低帧率下过渡也按预定 350ms 走完
                let dt = (now - s.nav_last).as_secs_f32().min(0.25);
                s.nav_last = now;
                let mut landed = None;
                let mut stage_for = None;
                if s.nav_phase == 1 {
                    s.nav_veil = (s.nav_veil + dt / 0.09).min(1.0);
                    if let Some(r) = s.nav_pending {
                        if s.nav_veil >= 0.85 && s.nav_stage.as_ref().map(|x| x.route) != Some(r) {
                            stage_for = Some(r);
                        }
                    }
                    if s.nav_veil >= 1.0 {
                        if let Some(r) = s.nav_pending.take() {
                            landed = Some(r);
                        }
                        s.nav_phase = 2;
                        s.nav_last = now;
                    }
                } else {
                    s.nav_veil = (s.nav_veil - dt / 0.26).max(0.0);
                    if s.nav_veil <= 0.0 {
                        s.nav_phase = 0;
                    }
                }
                (s.nav_phase, s.nav_veil, landed, stage_for)
            };
            if let Some(r) = stage_for {
                let t0 = Instant::now();
                let sg = prepare_route(&app2, &st, r);
                let ms = t0.elapsed().as_secs_f32() * 1000.0;
                if st.borrow().auto.is_some() {
                    dlog(&format!("ROUTE_STAGE route={r} prep={ms:.1}ms"));
                }
                st.borrow_mut().nav_stage = sg;
            }
            // ease-out：低帧率下首尾更缓，台阶感弱于线性
            let v = veil * veil * (3.0 - 2.0 * veil);
            // 变化太小就不提交，避免在低帧率机器上刷出无意义的整窗重绘
            let need = phase == 0 || (v - app2.get_veil()).abs() > 0.01;
            if need {
                app2.set_veil(if phase == 0 { 0.0 } else { v });
                let mut s = st.borrow_mut();
                s.nav_steps += 1;
            }
            if phase == 0 {
                let mut s = st.borrow_mut();
                if s.nav_steps > 0 {
                    let ms = s.nav_t0.elapsed().as_secs_f32() * 1000.0;
                    let steps = s.nav_steps;
                    s.nav_steps = 0;
                    drop(s);
                    if st.borrow().auto.is_some() {
                        dlog(&format!("NAV_END steps={steps} ms={ms:.0}"));
                    }
                }
            }
            if let Some(r) = landed {
                if r != 6 {
                    save_vinyl(&st);
                }
                let t0 = Instant::now();
                app2.set_route(r);
                let t1 = Instant::now();
                enter_route(&app2, &st, r);
                let t2 = Instant::now();
                if st.borrow().auto.is_some() {
                    dlog(&format!(
                        "ROUTE_STAGE route={r} set={:.1}ms enter={:.1}ms total={:.1}ms",
                        (t1 - t0).as_secs_f32() * 1000.0,
                        (t2 - t1).as_secs_f32() * 1000.0,
                        (t2 - t0).as_secs_f32() * 1000.0
                    ));
                }
            }
        });
    }

    // ---- 性能叠加（1s） ----
    let perf_timer = Timer::default();
    {
        let app2 = app.clone_strong();
        let st = state.clone();
        let fstats = frames.clone();
        perf_timer.start(TimerMode::Repeated, Duration::from_millis(1000), move || {
            if !app2.get_show_perf() {
                return;
            }
            let (ws, pv) = mem_mb();
            let (under, rate, total, cov) = {
                let s = st.borrow();
                let (under, rate) = match s.engine.as_ref() {
                    Some(e) => (e.underruns(), e.out_rate()),
                    None => (0, 0),
                };
                let (cn, cb) = s.covers.stats();
                (under, rate, s.total, format!("{cn} 张 / {} MB", cb / 1048576))
            };
            let from = {
                let g = fstats.lock().unwrap();
                g.intervals.len().saturating_sub(120)
            };
            let (fps, p99, jank, _) = fstats.lock().unwrap().stats_since(from);
            app2.set_perf_text(
                format!(
                    "FPS {fps:.1}  p99 {p99:.1}ms  jank {jank}\nWS {ws:.1} MB   Private {pv:.1} MB\ntracks {total}  cover {cov}\nunderrun {under}  out {rate}Hz"
                )
                .into(),
            );
        });
    }

    // ---- 启动：先读库秒开，再后台增量扫描 ----
    if let Some(pos) = args.iter().position(|a| a == "--scan") {
        if let Some(d) = args.get(pos + 1) {
            db.add_root(&PathBuf::from(d).to_string_lossy());
        }
    }
    refresh_total(&app, &state);
    {
        let fav = state.borrow().db.favorite_set();
        state.borrow_mut().fav = fav;
    }
    enter_route(&app, &state, 0);
    // 截图/验收用：直接从某个页面启动
    if let Some(pos) = args.iter().position(|a| a == "--route") {
        if let Some(r) = args.get(pos + 1).and_then(|s| s.parse::<i32>().ok()) {
            app.set_route(r);
            enter_route(&app, &state, r);
            dlog(&format!("START_ROUTE {r}"));
        }
    }
    dlog(&format!("DB_READY tracks={}", state.borrow().total));
    start_scan(&app, &state);

    // 调试/验收：直接播放指定 id，等库就绪与会话恢复后再执行
    if let Some(pos) = args.iter().position(|a| a == "--play-id") {
        if let Some(id) = args.get(pos + 1).and_then(|s| s.parse::<i64>().ok()) {
            dlog(&format!("QUEUE_PLAY id={id}"));
            state.borrow_mut().start_play = Some(id);
        }
    }

    if args.iter().any(|a| a == "--auto") || args.iter().any(|a| a == "--scroll-bench") {
        let fast = args.iter().any(|a| a == "--scroll-bench");
        state.borrow_mut().auto = Some(AutoPilot {
            start: None,
            schedule: build_schedule(fast),
            next: 0,
            mem_every: 0.0,
            next_mem: 0.0,
        });
        dlog(if fast { "AUTO_MODE_ON fast" } else { "AUTO_MODE_ON" });
    }
    if let Some(pos) = args.iter().position(|a| a == "--stress") {
        let mode = args.get(pos + 1).cloned().unwrap_or_default();
        let (schedule, mem_every) = build_stress(&mode);
        state.borrow_mut().auto = Some(AutoPilot {
            start: None,
            schedule,
            next: 0,
            mem_every,
            next_mem: mem_every,
        });
        dlog(&format!("STRESS_MODE {mode}"));
    }
    if let Some(pos) = args.iter().position(|a| a == "--vol") {
        if let Some(v) = args.get(pos + 1).and_then(|s| s.parse::<f32>().ok()) {
            app.set_volume(v.clamp(0.0, 1.0));
            if let Some(engine) = state.borrow().engine.as_ref() {
                engine.set_volume(app.get_volume());
            }
        }
    }

    app.set_show_perf(true);

    // ---- P7：托盘 / 全局热键 / 关闭行为 ----
    // 托盘图标随包更新：每次都覆盖写，旧数据目录里不会残留上一版图标
    let icon_path = dir.join("tray.ico");
    let _ = std::fs::write(&icon_path, include_bytes!("../assets/tray.ico"));
    let shell_rx = shell::spawn(Some(icon_path.as_path()));
    let tray_ready = shell::tray_ready();
    dlog(&format!("SHELL tray_ready={tray_ready}"));
    {
        let app2 = app.clone_strong();
        let st = state.clone();
        app.window().on_close_requested(move || {
            let to_tray = st.borrow().close_tray && shell::tray_ready();
            if to_tray {
                dlog("WINDOW_CLOSE to_tray");
                app2.window().hide();
                slint::CloseRequestResponse::KeepWindowShown
            } else {
                dlog("WINDOW_CLOSE exit");
                slint::quit_event_loop().ok();
                slint::CloseRequestResponse::HideWindow
            }
        });
    }
    let shell_timer = Timer::default();
    {
        let app2 = app.clone_strong();
        let st = state.clone();
        shell_timer.start(TimerMode::Repeated, Duration::from_millis(120), move || {
            loop {
                let ev = match shell_rx.try_recv() {
                    Ok(ev) => ev,
                    Err(_) => break,
                };
                match ev {
                    shell::Event::Toggle => {
                        dlog("SHELL toggle");
                        do_toggle_play(&app2, &st);
                    }
                    shell::Event::Next => {
                        dlog("SHELL next");
                        do_next(&app2, &st);
                    }
                    shell::Event::Prev => {
                        dlog("SHELL prev");
                        do_prev(&app2, &st);
                    }
                    shell::Event::Show => {
                        dlog("SHELL show");
                        app2.window().show();
                        app2.window().set_minimized(false);
                        shell::focus_main();
                    }
                    shell::Event::Settings => {
                        dlog("SHELL settings");
                        app2.window().show();
                        app2.window().set_minimized(false);
                        app2.set_route(7);
                        nav_to(&app2, &st, 7);
                        shell::focus_main();
                    }
                    shell::Event::Quit => {
                        dlog("SHELL quit");
                        slint::quit_event_loop().ok();
                    }
                }
            }
        });
    }

    app.show()?;
    // 窗口句柄在首帧后才确定：去掉系统标题栏（保留可缩放边缘），再设深色边框
    {
        let app2 = app.clone_strong();
        let st = state.clone();
        let icon_for_win = icon_path.clone();
        slint::Timer::single_shot(Duration::from_millis(120), move || {
            shell::make_borderless();
            // 窗口/任务栏图标：与托盘、安装包共用同一张 logo
            shell::set_window_icon(&icon_for_win);
            // 系统外框/边框色跟随当前主题，避免浅色下露出一圈黑边
            shell::set_window_frame(cfg_theme == 2);
            // winit 之后仍可能按初始样式把系统按钮加回来，起一个低频卫兵兜底
            shell::start_borderless_guard();
            // 诊断埋点默认关闭，仅 YOTIUM_WDIAG=1 时采集首次点击现场
            shell::start_wdiag();
            // 已经绘出首帧后主动提到前台：从终端/IDE 启动时新窗口可能落在
            // 别的窗口后面，提一下更符合预期（首次点击的根因不在这里）
            let ok = shell::activate_main();
            dlog(&format!("WIN_ACTIVATE ok={ok}"));
            // 无边框后客户区尺寸才等于窗口尺寸，重新记录普通模式的还原尺寸；
            // 同时把启动尺寸校正回 1120×640（高 DPI + 无边框创建时偶尔会把标题栏高度算进客户区）
            if !st.borrow().mini {
                app2.window().set_size(slint::WindowSize::Logical(slint::LogicalSize::new(
                    1120.0, 640.0,
                )));
            }
            let sz = app2.window().size();
            st.borrow_mut().normal_size = (sz.width, sz.height);
        });
    }
    // 窗口放到屏幕左上角偏内一点，避免超出小屏（Slint 的 x/y 属性已废弃）
    app.window().set_position(slint::WindowPosition::Physical(slint::PhysicalPosition::new(20, 20)));
    {
        let sz = app.window().size();
        let mut s = state.borrow_mut();
        s.normal_size = (sz.width, sz.height);
        s.normal_pos = (20, 20);
    }
    if cfg_opacity < 0.999 {
        shell::set_opacity(cfg_opacity);
    }
    if args.iter().any(|a| a == "--mini") {
        // 等首帧后再切，此时窗口句柄与 DPI 才是确定的
        let weak = app.as_weak();
        let st = state.clone();
        slint::Timer::single_shot(Duration::from_millis(500), move || {
            if let Some(a) = weak.upgrade() {
                toggle_mini(&a, &st);
            }
        });
    }
    dlog("WINDOW_SHOWN");
    // 关闭到托盘时窗口不可见，普通 run_event_loop 会在“无可见窗口”时退出进程
    slint::run_event_loop_until_quit()?;
    save_vinyl(&state);
    Ok(())
}

fn refresh_total(app: &AppWindow, state: &Rc<RefCell<AppState>>) {
    let total = state.borrow().db.track_count();
    {
        let mut s = state.borrow_mut();
        let changed = s.total != total;
        s.total = total;
        if changed {
            let ids = s.db.all_ids();
            s.queue.sync_ids(ids);
        }
        // 曲库歌曲总数只在曲库页内显示，顶栏不再重复
        app.set_status_text("就绪".into());
    }
    sync_nav(app, state);
}

/// 左侧竖向导航胶囊的计数：曲库/专辑/艺人/歌单/收藏取条目总数，
/// 统计取「累计收听达到曲目时长 N%」的曲目数与这些曲目的累计时长（N 由设置决定）
fn sync_nav(app: &AppWindow, state: &Rc<RefCell<AppState>>) {
    let (lib, albums, artists, playlists, favs, stat, stat_ms) = {
        let s = state.borrow();
        let (c90, ms) = s.db.completed_at(s.stats_pct as f64 / 100.0);
        (
            s.db.track_count(),
            s.db.album_count(),
            s.db.artist_count(),
            s.db.playlists().len(),
            s.db.favorite_count(),
            c90,
            ms,
        )
    };
    app.set_nav_lib(lib as i32);
    app.set_nav_album(albums as i32);
    app.set_nav_artist(artists as i32);
    app.set_nav_playlist(playlists as i32);
    app.set_nav_fav(favs as i32);
    app.set_nav_stat(stat as i32);
    app.set_nav_stat_time(fmt_span(stat_ms).into());
}

/// 列表就绪后恢复上次的曲目与进度（默认保持暂停；开启「启动后自动播放」则直接播放）
fn try_restore(app: &AppWindow, state: &Rc<RefCell<AppState>>) {
    let item = {
        let mut s = state.borrow_mut();
        if s.queue.len() == 0 {
            return;
        }
        s.restore.take()
    };
    let Some((id, pos)) = item else { return };
    let exists = {
        let s = state.borrow();
        s.queue.ids.contains(&id)
    };
    if !exists {
        dlog(&format!("RESTORE_MISSING id={id}"));
        return;
    }
    let autoplay = state
        .borrow()
        .db
        .setting("play.autoplay")
        .map(|v| v == "1")
        .unwrap_or(false);
    play_track(app, state, id, pos, autoplay);
    dlog(&format!("RESTORED id={id} pos={pos:.2} autoplay={autoplay}"));
}

fn start_scan(app: &AppWindow, state: &Rc<RefCell<AppState>>) {
    let (tx, rx) = crossbeam_channel::unbounded();
    let (db, covers_dir, roots) = {
        let mut s = state.borrow_mut();
        s.lib_rx = Some(rx);
        let roots: Vec<PathBuf> = s.db.roots().into_iter().map(PathBuf::from).collect();
        (s.db.clone(), s.covers.dir().to_path_buf(), roots)
    };
    if roots.is_empty() {
        state.borrow_mut().lib_rx = None;
        app.set_status_text("还没有曲库目录，点右上角「选择音乐文件夹」".into());
        return;
    }
    app.set_status_text(format!("后台扫描 {} 个目录…", roots.len()).into());
    dlog(&format!("SCAN_START roots={}", roots.len()));
    std::thread::spawn(move || library::scan(db, covers_dir, roots, tx));
}

/// 把数据库里的曲库目录同步到设置页列表
fn sync_roots(app: &AppWindow, state: &Rc<RefCell<AppState>>) {
    let roots = state.borrow().db.roots();
    let model: Vec<slint::SharedString> = roots.into_iter().map(|r| r.into()).collect();
    app.set_lib_roots(slint::ModelRc::new(slint::VecModel::from(model)));
}

fn do_toggle_play(app: &AppWindow, state: &Rc<RefCell<AppState>>) {
    let paused_now = {
        let s = state.borrow();
        let Some(engine) = s.engine.as_ref() else { return };
        if s.current_id.is_none() {
            true
        } else {
            !engine.is_paused()
        }
    };
    if state.borrow().current_id.is_none() {
        play_abs(app, state, 0);
        return;
    }
    let s = state.borrow();
    if let Some(engine) = s.engine.as_ref() {
        engine.set_paused(paused_now);
    }
    drop(s);
    app.set_is_playing(!paused_now);
    if paused_now {
        save_vinyl(state);
    }
    dlog(if paused_now { "UI_PAUSE" } else { "UI_RESUME" });
}

fn do_next(app: &AppWindow, state: &Rc<RefCell<AppState>>) {
    let id = {
        let mut s = state.borrow_mut();
        if s.queue.len() == 0 {
            return;
        }
        s.queue.next(false)
    };
    if let Some(id) = id {
        dlog(&format!("QUEUE_NEXT id={id}"));
        play_track(app, state, id, 0.0, true);
    }
}

fn do_prev(app: &AppWindow, state: &Rc<RefCell<AppState>>) {
    let id = {
        let mut s = state.borrow_mut();
        if s.queue.len() == 0 {
            return;
        }
        s.queue.prev()
    };
    if let Some(id) = id {
        dlog(&format!("QUEUE_PREV id={id}"));
        play_track(app, state, id, 0.0, true);
    }
}

/// 迷你窗切换：进入前记住普通尺寸/位置，退出时原样还原；反复切换不漂移。
fn toggle_mini(app: &AppWindow, state: &Rc<RefCell<AppState>>) {
    let w = app.window();
    let (mini, saved_size, saved_pos) = {
        let s = state.borrow();
        (s.mini, s.normal_size, s.normal_pos)
    };
    if mini {
        w.set_size(slint::PhysicalSize::new(saved_size.0, saved_size.1));
        w.set_position(slint::PhysicalPosition::new(saved_pos.0, saved_pos.1));
        let restore_max = state.borrow().normal_max;
        {
            let mut s = state.borrow_mut();
            s.mini = false;
            s.mini_at = Instant::now();
        }
        app.set_mini(false);
        if restore_max {
            w.set_maximized(true);
        }
        // 布局切回主界面后，最小尺寸约束也随之变大；再补一次设定，确保尺寸真的落回去
        let weak = app.as_weak();
        let back = slint::PhysicalSize::new(saved_size.0, saved_size.1);
        slint::Timer::single_shot(Duration::from_millis(140), move || {
            if let Some(a) = weak.upgrade() {
                if !a.get_mini() {
                    a.window().set_size(back);
                    a.window().set_position(slint::PhysicalPosition::new(saved_pos.0, saved_pos.1));
                    shell::ensure_borderless();
                }
            }
        });
        shell::ensure_borderless();
        dlog(&format!(
            "MINI off size={}x{} pos={},{} max={restore_max}",
            saved_size.0, saved_size.1, saved_pos.0, saved_pos.1
        ));
    } else {
        // 刚从迷你恢复的 350ms 内窗口尺寸可能还没落到新值，直接用上次记录
        let cooldown = state.borrow().mini_at.elapsed() < std::time::Duration::from_millis(350);
        let (cur_size, cur_pos) = if cooldown {
            (slint::PhysicalSize::new(saved_size.0, saved_size.1), slint::PhysicalPosition::new(saved_pos.0, saved_pos.1))
        } else {
            (w.size(), w.position())
        };
        let was_max = w.is_maximized() && !cooldown;
        if was_max {
            w.set_maximized(false);
        }
        let sf = shell::dpi_scale();
        let ms = slint::PhysicalSize::new((380.0 * sf).round() as u32, (140.0 * sf).round() as u32);
        {
            let mut s = state.borrow_mut();
            s.normal_size = (cur_size.width, cur_size.height);
            s.normal_pos = (cur_pos.x, cur_pos.y);
            s.normal_max = was_max;
            s.mini = true;
            s.mini_at = Instant::now();
        }
        app.set_mini(true);
        w.set_size(ms);
        w.set_position(cur_pos);
        // 主界面撤掉后最小尺寸才变小，等一次重排再钉一次尺寸
        let weak = app.as_weak();
        slint::Timer::single_shot(Duration::from_millis(120), move || {
            if let Some(a) = weak.upgrade() {
                if a.get_mini() {
                    a.window().set_size(ms);
                    a.window().set_position(cur_pos);
                    shell::ensure_borderless();
                }
            }
        });
        shell::ensure_borderless();
        dlog(&format!(
            "MINI on from={}x{} pos={},{} max={was_max} → {}x{}",
            cur_size.width, cur_size.height, cur_pos.x, cur_pos.y, ms.width, ms.height
        ));
    }
}

fn drain_lib(app: &AppWindow, state: &Rc<RefCell<AppState>>) {
    loop {
        let ev = {
            let s = state.borrow();
            match s.lib_rx.as_ref() {
                Some(rx) => rx.try_recv(),
                None => return,
            }
        };
        let ev = match ev {
            Ok(ev) => ev,
            Err(TryRecvError::Empty) => break,
            Err(TryRecvError::Disconnected) => {
                state.borrow_mut().lib_rx = None;
                break;
            }
        };
        match ev {
            library::LibEvent::Ready => {
                refresh_total(app, state);
                let fav = state.borrow().db.favorite_set();
                state.borrow_mut().fav = fav;
                if app.get_route() == 0 {
                    enter_route(app, state, 0);
                }
                try_restore(app, state);
                let pending = state.borrow_mut().start_play.take();
                if let Some(id) = pending {
                    dlog(&format!("START_PLAY id={id}"));
                    play_track(app, state, id, 0.0, true);
                }
            }
            library::LibEvent::Progress { done, total } => {
                app.set_status_text(format!("解析 {done}/{total}…").into());
            }
            library::LibEvent::RootMissing(p) => {
                dlog(&format!("SCAN_ROOT_MISSING {p}"));
            }
            library::LibEvent::Finished {
                added,
                updated,
                removed,
                total,
                ms,
            } => {
                refresh_total(app, state);
                state.borrow_mut().lib_rx = None;
                if app.get_route() == 0 {
                    enter_route(app, state, 0);
                }
                let (ws, pv) = mem_mb();
                let msg = if added == 0 && updated == 0 && removed == 0 {
                    "扫描完成".to_string()
                } else {
                    format!("扫描完成 · 新增 {added} · 更新 {updated} · 移除 {removed}")
                };
                app.set_status_text(msg.into());
                dlog(&format!(
                    "SCAN_DONE changed={total} added={added} updated={updated} removed={removed} ms={ms} tracks={} ws={ws:.1}MB pws={pv:.1}MB",
                    state.borrow().total
                ));
            }
        }
    }
}

/// 把当前列表的排序下拉内容同步到 UI
fn sync_sort_ui(app: &AppWindow, state: &Rc<RefCell<AppState>>, route: i32) {
    let s = state.borrow();
    let idx = sort_idx(route);
    let labels: Vec<slint::SharedString> =
        sort_options(idx).iter().map(|(l, _)| (*l).into()).collect();
    app.set_sort_labels(ModelRc::new(VecModel::from(labels)));
    app.set_sort_index(sort_pos(idx, s.sorts[idx]));
    app.set_sort_desc(s.sort_desc[idx]);
}

/// 排序变化后重建当前列表
fn reload_list_for_sort(app: &AppWindow, state: &Rc<RefCell<AppState>>, route: i32) {
    if route == 8 {
        let sel = state.borrow().detail_sel.clone();
        if let Some(sel) = sel {
            open_detail(app, state, sel);
        }
        return;
    }
    if route == 5 {
        reload_search(app, state);
        return;
    }
    if route == 10 || (route > 5 && route != 9) {
        return;
    }
    match route {
        0 => app.set_scroll_library(0.0),
        1 => app.set_scroll_albums(0.0),
        2 => app.set_scroll_artists(0.0),
        3 => app.set_scroll_playlists(0.0),
        4 => app.set_scroll_favorites(0.0),
        9 => app.set_scroll_recents(0.0),
        _ => {}
    }
    enter_route(app, state, route);
}

/// 底部轻提示：一次性操作反馈（定位、收藏、失败等），约 2 秒后淡出，不占用顶栏
fn flash_status(app: &AppWindow, msg: &str) {
    app.set_toast_text(msg.into());
    app.set_toast_on(true);
    let gen = TOAST_GEN.fetch_add(1, Ordering::Relaxed) + 1;
    let app2 = app.clone_strong();
    slint::Timer::single_shot(Duration::from_millis(2000), move || {
        // 期间又来了新提示就不关，交给新提示自己的计时器
        if TOAST_GEN.load(Ordering::Relaxed) == gen {
            app2.set_toast_on(false);
        }
    });
    dlog(&format!("TOAST {msg}"));
}

/// 定位当前播放曲目：在当前列表里找到它并滚到视野内
fn locate_current(app: &AppWindow, state: &Rc<RefCell<AppState>>) {
    let route = app.get_route();
    let (cur, sort, desc, q) = {
        let s = state.borrow();
        let idx = sort_idx(route);
        (s.current_id, s.sorts[idx], s.sort_desc[idx], s.search_q.clone())
    };
    let Some(cur) = cur else {
        dlog("LOCATE none");
        flash_status(app, "当前没有正在播放的曲目");
        return;
    };
    let (found, title) = {
        let s = state.borrow();
        let db = &s.db;
        let Some(t) = db.track(cur) else {
            flash_status(app, "找不到当前曲目");
            return;
        };
        let idx = match route {
            0 => db.all_ids_sorted(sort, desc).iter().position(|id| *id == cur),
            4 => db.favorites_sorted(sort, desc, 0, 1_000_000).iter().position(|r| r.id == cur),
            5 => db
                .search_page_sorted(&q, sort, desc, 0, 1_000_000)
                .iter()
                .position(|r| r.id == cur),
            9 => db.all_ids_sorted(sort, desc).iter().position(|id| *id == cur),
            1 => db
                .albums_sorted(sort, desc, 0, 1_000_000)
                .iter()
                .position(|r| r.album == t.album),
            2 => db
                .artists_page_sorted(sort, desc, 0, 1_000_000)
                .iter()
                .position(|r| r.artist == t.artist),
            3 => db
                .playlist_of_track(cur)
                .and_then(|pid| db.playlists_sorted(sort, desc).iter().position(|p| p.id == pid)),
            8 => s.detail.all_ids.iter().position(|id| *id == cur),
            _ => None,
        };
        (idx, t.title.clone())
    };
    let Some(i) = found else {
        dlog(&format!("LOCATE miss route={route} track={cur}"));
        flash_status(app, "当前列表里没有正在播放的曲目");
        return;
    };
    // 行高：曲目 56px、专辑/艺人卡片 76px（双列）；留一行余量
    let row_h = if route == 1 || route == 2 { 76.0 } else { 56.0 };
    // 夹到列表真实末尾：视口 = 窗口高 - 顶栏 56 - 底栏 102 - 页头（18 + 36 + 8 + 26 + 8）。
    // 越界会把窗口外的缓冲行顶进视野，看起来就像「停在缓冲区」。
    let scale = app.window().scale_factor();
    let win_h = app.window().size().height as f32 / scale;
    let viewport = (win_h - 56.0 - 102.0 - 96.0).max(120.0);
    let total = if route == 8 {
        state.borrow().detail.total
    } else {
        app.get_rows_total() as usize
    };
    let lanes = if route == 1 || route == 2 {
        (total + 1) / 2
    } else {
        total
    };
    let end = (lanes as f32 * row_h + 10.0 - viewport).max(0.0);
    // 双列卡片：列表下标是项目下标，滚动量要按「行（lane）」算
    let lane = if route == 1 || route == 2 { i / 2 } else { i };
    let y = -(lane as f32 * row_h - 80.0).clamp(0.0, end);
    match route {
        0 => app.set_scroll_library(y),
        1 => app.set_scroll_albums(y),
        2 => app.set_scroll_artists(y),
        3 => app.set_scroll_playlists(y),
        4 => app.set_scroll_favorites(y),
        5 => app.set_scroll_search(y),
        8 => app.set_scroll_detail(y),
        9 => app.set_scroll_recents(y),
        _ => {}
    }
    // 跳过去之后把目标行选中：只滚动不选中时，行没有描边/底色，看不出落在哪一项
    if route == 8 {
        app.set_detail_sel(i as i32);
    } else {
        app.set_list_sel(i as i32);
        app.set_detail_sel(-1);
    }
    dlog(&format!("LOCATE route={route} index={i} track={cur} y={y:.0}"));
    flash_status(app, &format!("已定位到《{title}》"));
}

/// 页面当前滚动位置（Flickable content-y 为负值）
fn page_scroll(app: &AppWindow, route: i32) -> f32 {
    match route {
        0 => app.get_scroll_library(),
        1 => app.get_scroll_albums(),
        2 => app.get_scroll_artists(),
        3 => app.get_scroll_playlists(),
        4 => app.get_scroll_favorites(),
        5 => app.get_scroll_search(),
        8 => app.get_scroll_detail(),
        9 => app.get_scroll_recents(),
        _ => 0.0,
    }
}

/// settings 里每个列表排序的 key，顺序与 AppState::sorts 一致
const SORT_KEYS: [&str; 8] = [
    "library", "albums", "artists", "playlists", "favorites", "search", "recents", "detail",
];

/// 路由 → sorts 下标
fn sort_idx(route: i32) -> usize {
    match route {
        0 | 1 | 2 | 3 | 4 | 5 => route as usize,
        9 => 6,
        _ => 7,
    }
}

/// 每个列表可选的排序项：(显示文案, 排序值)
fn sort_options(list: usize) -> &'static [(&'static str, i32)] {
    match list {
        0 => &[
            ("专辑与音轨", 0),
            ("标题", 1),
            ("艺人", 2),
            ("专辑", 3),
            ("时长", 4),
            ("加入曲库时间", 5),
            ("播放次数", 6),
            ("文件修改时间", 7),
        ],
        1 | 2 | 3 => &[("名称", 0), ("曲目数", 1)],
        4 => &[
            ("收藏时间", 0),
            ("标题", 1),
            ("艺人", 2),
            ("时长", 4),
            ("加入曲库时间", 5),
            ("播放次数", 6),
            ("文件修改时间", 7),
        ],
        5 => &[
            ("默认", 0),
            ("标题", 1),
            ("艺人", 2),
            ("时长", 4),
            ("加入曲库时间", 5),
            ("播放次数", 6),
            ("文件修改时间", 7),
        ],
        // 标签页：按标签（标题）/ 时长 / 修改时间
        6 => &[
            ("默认", 0),
            ("标签", 1),
            ("时长", 4),
            ("修改时间", 7),
        ],
        _ => &[
            ("碟号与音轨", 0),
            ("标题", 1),
            ("时长", 4),
            ("加入曲库时间", 5),
            ("文件修改时间", 7),
        ],
    }
}

/// 把列表当前排序值换算成下拉框下标
fn sort_pos(list: usize, value: i32) -> i32 {
    sort_options(list)
        .iter()
        .position(|(_, v)| *v == value)
        .unwrap_or(0) as i32
}

fn fetch_rows(
    db: &Db,
    view: &ListView,
    fav: &std::collections::HashSet<i64>,
    q: &str,
    start: usize,
    len: usize,
) -> Vec<RowData> {
    fetch_rows_by(db, view.mode, view.from_cache, &view.cache, fav, q, view.sort, view.desc, start, len)
}

fn fetch_rows_by(
    db: &Db,
    mode: i32,
    from_cache: bool,
    cache: &[RowData],
    fav: &std::collections::HashSet<i64>,
    q: &str,
    sort: i32,
    desc: bool,
    start: usize,
    len: usize,
) -> Vec<RowData> {
    if from_cache {
        return cache.iter().skip(start).take(len).cloned().collect();
    }
    match mode {
        0 => db.tracks_page_sorted(sort, desc, start, len).into_iter().map(|t| track_to_row(t, fav)).collect(),
        1 => db.albums_sorted(sort, desc, start, len).into_iter().map(album_to_row).collect(),
        2 => db.artists_page_sorted(sort, desc, start, len).into_iter().map(artist_to_row).collect(),
        4 => db.favorites_sorted(sort, desc, start, len).into_iter().map(|t| track_to_row(t, fav)).collect(),
        5 => db.search_page_sorted(q, sort, desc, start, len).into_iter().map(|t| track_to_row(t, fav)).collect(),
        _ => Vec::new(),
    }
}

/// 窗口项目数：单列 11 行可见 + 两侧各 3 行缓冲；双列卡片更高，可见 6 行
fn window_len(cols: usize) -> usize {
    if cols == 2 {
        (6 + 2 * BUFFER_ROWS) * 2
    } else {
        LIST_WIN_ROWS
    }
}

/// 窗口下标范围：可见行 + 两侧缓冲（与页面实际高度无关）
/// 双列时 scroll/cell_h 得到的是「行（lane）」下标，必须换算成项目下标，
/// 否则卡片窗口会落在实际可见位置的一半处（滚动后一片空白）。
fn window_range(scroll: f32, total: usize, cell_h: f32, cols: usize) -> (usize, usize, usize) {
    if total == 0 {
        return (0, 0, 0);
    }
    let lanes = (total + cols - 1) / cols;
    let first_lane = ((scroll / cell_h).floor() as usize).min(lanes - 1);
    let win = window_len(cols);
    let win_lanes = win / cols;
    // 双列卡片按整行对齐，否则窗口内第一张会落到右列
    let start_lane = first_lane
        .saturating_sub(BUFFER_ROWS)
        .min(lanes.saturating_sub(win_lanes));
    let start = start_lane * cols;
    let len = win.min(total - start);
    // 可见区间在窗口内的相对下标
    let vis_first = first_lane * cols - start;
    let vis_lanes = (win_lanes - 2 * BUFFER_ROWS).max(1);
    let vis_len = (vis_lanes * cols).min(len.saturating_sub(vis_first));
    (start, vis_first, vis_len)
}

/// 写一行到模型（真正的元素更新）
fn write_row(
    view: &mut ListView,
    i: usize,
    row: &RowData,
    current: Option<i64>,
    covers: &covers::CoverCache,
    selected: &std::collections::HashSet<i64>,
) {
    let is_cur = matches!(row.sel, Sel::Track(id) if Some(id) == current);
    let is_sel = matches!(row.sel, Sel::Track(id) if selected.contains(&id));
    if view.filled.get(i).copied() == Some(true) && view.rows.get(i) == Some(row) {
        if let Some(mut it) = view.model.row_data(i) {
            if it.is_current != is_cur || it.is_fav != row.is_fav || it.is_selected != is_sel {
                it.is_current = is_cur;
                it.is_fav = row.is_fav;
                it.is_selected = is_sel;
                view.model.set_row_data(i, it);
            }
        }
        return;
    }
    let item = row_item(row, current, covers, selected);
    while view.model.row_count() <= i {
        view.model.push(RowItem::default());
    }
    view.model.set_row_data(i, item);
    if let Some(f) = view.filled.get_mut(i) {
        *f = true;
    } else {
        view.filled.resize(i + 1, false);
        view.filled[i] = true;
    }
}

/// 把一段行灌进模型。
/// 窗口搬移时只立即写「可见行」，其余先占位（只在缓冲区，不可见），由 [`flush_rows`] 分批补齐；
/// 同一窗口的刷新则整窗更新（内容没变的行只改高亮/收藏，避免重建图像）。
fn apply_rows(
    view: &mut ListView,
    start: usize,
    rows: Vec<RowData>,
    current: Option<i64>,
    covers: &covers::CoverCache,
    selected: &std::collections::HashSet<i64>,
    vis: (usize, usize),
) {
    let shifted = view.start != start || view.rows.len() != rows.len();
    view.start = start;
    view.rows = rows;
    view.filled = vec![false; view.rows.len()];
    let n = view.rows.len();
    if shifted {
        let (vis_first, vis_len) = vis;
        let lo = vis_first.min(n);
        let hi = (vis_first + vis_len).min(n);
        for i in lo..hi {
            let row = view.rows[i].clone();
            write_row(view, i, &row, current, covers, selected);
        }
        // 其余行先占位，保证下标对齐（占位行位于缓冲区，正常滚动时不可见）
        while view.model.row_count() < n {
            view.model.push(RowItem::default());
        }
        persist_fill_order(view, lo, hi);
    } else {
        for i in 0..n {
            let row = view.rows[i].clone();
            write_row(view, i, &row, current, covers, selected);
        }
    }
}

/// 记录待补齐行的顺序：可见区以下优先（滚动方向），再补上方缓冲。
/// 用 `pop()` 取：先弹出下标小的，即先补可见区紧邻的一行。
fn persist_fill_order(view: &mut ListView, lo: usize, hi: usize) {
    let mut order: Vec<usize> = (0..lo).collect();
    order.extend((hi..view.rows.len()).rev());
    view.defer_order = order;
}

/// 每 tick 补齐若干行（先补可见区下方，再补上方），返回仍未补齐的行数
fn flush_rows(
    view: &mut ListView,
    current: Option<i64>,
    covers: &covers::CoverCache,
    selected: &std::collections::HashSet<i64>,
    budget: usize,
) -> usize {
    let mut done = 0;
    while done < budget {
        let Some(i) = view.defer_order.pop() else { break };
        if i >= view.rows.len() {
            continue;
        }
        if view.filled.get(i).copied() == Some(true) {
            continue;
        }
        let row = view.rows[i].clone();
        write_row(view, i, &row, current, covers, selected);
        done += 1;
    }
    view.defer_order.iter().filter(|&&i| view.filled.get(i).copied() != Some(true)).count()
}

fn refresh_fav_flags(view: &mut ListView, fav: &std::collections::HashSet<i64>) {
    for i in 0..view.rows.len().min(view.model.row_count()) {
        let want = match view.rows[i].sel {
            Sel::Track(id) => fav.contains(&id),
            _ => false,
        };
        view.rows[i].is_fav = want;
        if let Some(mut it) = view.model.row_data(i) {
            if it.is_fav != want {
                it.is_fav = want;
                view.model.set_row_data(i, it);
            }
        }
    }
}

/// 按滚动位置重设浏览页窗口；只对变化的行做 model 更新。
fn sync_browse(app: &AppWindow, state: &Rc<RefCell<AppState>>) {
    let t0 = Instant::now();
    let route = app.get_route();
    if route > 5 && route != 9 {
        return;
    }
    let scroll = (-page_scroll(app, route)).max(0.0);
    let mut guard = state.borrow_mut();
    let s = &mut *guard;
    let total = s.list.total;
    if total == 0 {
        if s.list.model.row_count() > 0 || !s.list.rows.is_empty() {
            s.list.model.clear();
            s.list.rows.clear();
            s.list.start = usize::MAX;
            app.set_rows_start(0);
        }
        return;
    }
    let (start, vis_first, vis_len) = window_range(scroll, total, route_cell_h(route), route_cols(route));
    let len = window_len(route_cols(route)).min(total - start);
    if s.list.start == start && s.list.rows.len() == len {
        return;
    }
    let rows = fetch_rows(&s.db, &s.list, &s.fav, &s.search_q, start, len);
    if rows.is_empty() {
        return;
    }
    let len = rows.len();
    apply_rows(&mut s.list, start, rows, s.current_id, &s.covers, &s.selected, (vis_first, vis_len));
    app.set_rows_start(start as i32);
    let ms = t0.elapsed().as_secs_f32() * 1000.0;
    if s.auto.is_some() {
        let t = START.get().map(|x| x.elapsed().as_secs_f32() * 1000.0).unwrap_or(0.0);
        dlog(&format!("WIN_SHIFT route={route} start={start} len={len} vis={vis_first}+{vis_len} dur={ms:.1}ms t={t:.0}ms"));
    }
}

/// 收听时长文案：不足 1 分钟按秒，1 小时以内按分钟，更长按小时 + 分钟
fn fmt_span(ms: i64) -> String {
    let secs = (ms.max(0) / 1000) as u64;
    if secs < 60 {
        format!("{secs} 秒")
    } else if secs < 3600 {
        format!("{} 分钟", secs / 60)
    } else {
        format!("{} 小时 {} 分", secs / 3600, (secs % 3600) / 60)
    }
}

/// 热力图最多往回翻几期：周 156 周 / 月 36 个月 / 年 3 个自然年（含当年）
fn heat_max_back(gran: i32) -> i32 {
    match gran {
        1 => 35,
        2 => 2,
        _ => 155,
    }
}

/// 周区间文字：同月只写一次月份，跨月/跨年逐段补全
fn week_label(cells: &[db::HeatCell]) -> String {
    let a = cells.first().map(|c| c.label.as_str()).unwrap_or("");
    let b = cells.last().map(|c| c.label.as_str()).unwrap_or("");
    if a.len() < 10 || b.len() < 10 {
        return String::new();
    }
    let (ay, am, ad) = (&a[0..4], &a[5..7], &a[8..10]);
    let (by, bm, bd) = (&b[0..4], &b[5..7], &b[8..10]);
    if ay != by {
        format!("{ay}/{am}/{ad} – {by}/{bm}/{bd}")
    } else if am != bm {
        format!("{ay}/{am}/{ad} – {bm}/{bd}")
    } else {
        format!("{ay}/{am}/{ad} – {bd}")
    }
}

/// 星期几的中文短名：0 周日 … 6 周六
fn wd_short(wd: i64) -> &'static str {
    match wd {
        0 => "周日",
        1 => "周一",
        2 => "周二",
        3 => "周三",
        4 => "周四",
        5 => "周五",
        _ => "周六",
    }
}

/// 横轴刻度：周一天一个日期，月七个星期表头，年按月分界
fn heat_ticks(cells: &[db::HeatCell], gran: i32, rows: i32, week_start: i32) -> Vec<HeatTick> {
    let rows = rows.max(1) as usize;
    let mut out: Vec<HeatTick> = Vec::new();
    if gran == 0 {
        for (i, c) in cells.iter().enumerate() {
            if c.label.len() < 10 {
                continue;
            }
            out.push(HeatTick {
                col: i as i32,
                label: format!("{}/{}", &c.label[5..7], &c.label[8..10]).into(),
            });
        }
        return out;
    }
    if gran == 1 {
        // 日历排布：每一列固定是一个星期几，表头按起始日轮转
        for col in 0..7 {
            let wd = (col + week_start) % 7;
            out.push(HeatTick { col, label: wd_short(wd as i64).into() });
        }
        return out;
    }
    let mut last: &str = "";
    for (i, c) in cells.iter().enumerate() {
        if c.label.len() < 7 {
            continue;
        }
        let m = &c.label[5..7];
        if m == last {
            continue;
        }
        let y = &c.label[..4];
        let col = (i / rows) as i32;
        // 同一列已打过刻度就跳过，避免相邻月份挤在同一列
        if out.last().map(|t| t.col) == Some(col) {
            last = m;
            continue;
        }
        let label = if m == "01" {
            format!("{}年", y)
        } else {
            format!("{}月", m.parse::<i32>().unwrap_or(0))
        };
        out.push(HeatTick { col, label: label.into() });
        last = m;
    }
    out
}

/// 统计页：概览数字 / Top 10 / 时间格子（周 / 月 / 年）
fn sync_stats(app: &AppWindow, state: &Rc<RefCell<AppState>>) {
    let t0 = Instant::now();
    let (plays, ms, completed, timed, tops, cells, gran, back, max_back, days, week_start) = {
        let s = state.borrow();
        let (plays, ms, completed, timed) = s.db.history_totals();
        let tops = s.db.top_tracks(10);
        let gran = s.stats_gran.clamp(0, 2);
        let max_back = heat_max_back(gran);
        let back = s.stats_back[gran as usize].clamp(0, max_back);
        let week_start = s.stats_week_start;
        let start = s.db.period_start(gran, back as i64, week_start as i64);
        let days = s.db.period_days(gran, &start);
        let cells = s.db.heat_range(&start, days);
        (plays, ms, completed, timed, tops, cells, gran, back, max_back, days, week_start)
    };

    app.set_stat_duration(fmt_span(ms).into());
    app.set_stat_plays(plays.min(i32::MAX as i64) as i32);
    // 平均值只按「有时长记录」的播放算：老库的行只有次数没有时长
    app.set_stat_avg(if timed > 0 { fmt_span(ms / timed).into() } else { "--".into() });
    app.set_stat_completed(format!("{} 次", completed).into());

    // 「听完 N%」口径：曲目数 / 占全库比例 / 这些曲目的累计收听时长
    let (p90, p90_ms, stats_pct) = {
        let s = state.borrow();
        let (a, b) = s.db.completed_at(s.stats_pct as f64 / 100.0);
        (a, b, s.stats_pct)
    };
    app.set_stat_pct(stats_pct);
    let lib_total = state.borrow().db.track_count().max(1) as i64;
    let pct = (p90 as f64 * 100.0 / lib_total as f64 * 10.0).round() / 10.0;
    app.set_stat_p90_count(p90.min(i32::MAX as i64) as i32);
    app.set_stat_p90_ratio(format!("{pct}%").into());
    app.set_stat_p90_time(fmt_span(p90_ms).into());

    // Top 10（封面走行缩略图缓存，未命中则排队解码）
    let mut items = Vec::with_capacity(tops.len());
    {
        let s = state.borrow();
        for t in &tops {
            let cover = match t.cover {
                Some(h) => {
                    let got = s.covers.get(h, covers::LIST_PX);
                    if got.is_none() {
                        s.covers.request(h, covers::LIST_PX);
                    }
                    got
                }
                None => None,
            };
            items.push(StatTrack {
                title: t.title.clone().into(),
                artist: t.artist.clone().into(),
                plays: t.plays.min(i32::MAX as i64) as i32,
                dur: fmt_span(t.ms).into(),
                cover: cover.map(slint::Image::from_rgba8).unwrap_or_default(),
                has_cover: t.cover.is_some(),
            });
        }
    }
    app.set_stat_tops(ModelRc::new(VecModel::from(items)));

    // 时间格子：按「时长」与「次数」各自的相对量取较大档位；悬停文案由每格自带
    let max_ms = cells.iter().map(|c| c.ms).max().unwrap_or(0);
    let max_plays = cells.iter().map(|c| c.plays).max().unwrap_or(0);
    let (mut sum_ms, mut sum_plays) = (0i64, 0i64);
    let mut heat = Vec::with_capacity(cells.len());
    for c in &cells {
        sum_ms += c.ms;
        sum_plays += c.plays;
        let lv = |v: i64, top: i64| -> i32 {
            if v <= 0 || top <= 0 {
                0
            } else {
                ((v as f64 / top as f64 * 4.0).ceil() as i32).clamp(1, 4)
            }
        };
        let level = lv(c.ms, max_ms).max(lv(c.plays, max_plays));
        // 悬停明细：日期 + 星期 + 时长 + 次数
        let day = if c.label.is_empty() {
            String::new()
        } else {
            format!("{} {}", c.label, wd_short(c.wd))
        };
        let label = if day.is_empty() {
            String::new()
        } else if c.plays <= 0 {
            format!("{day} · 没有收听")
        } else if c.ms > 0 {
            format!("{} · {} · {} 次", day, fmt_span(c.ms), c.plays)
        } else {
            format!("{} · 未记录时长 · {} 次", day, c.plays)
        };
        heat.push(HeatCell { level, label: label.into() });
    }
    // 布局：周 1 行 × 7 列；月按日历 7 列、行数随当月天数；年 7 行 × 53 列
    let (rows, cols, pad): (i32, i32, i32) = match gran {
        1 => {
            let pad = if cells.is_empty() {
                0
            } else {
                (((cells[0].wd - week_start as i64) + 7) % 7) as i32
            };
            let rows = ((heat.len() as i32 + pad + 6) / 7).max(1);
            (rows, 7, pad)
        }
        2 => (7, ((heat.len() as i32 + 6) / 7).max(1), 0),
        _ => (1, (heat.len() as i32).max(1), 0),
    };
    let ticks = heat_ticks(&cells, gran, rows, week_start);
    app.set_heat_gran(gran);
    app.set_heat_rows(rows);
    app.set_heat_cols(cols);
    app.set_heat_pad(pad);
    app.set_heat_ticks(ModelRc::new(VecModel::from(ticks)));
    app.set_heat_hover(-1);
    app.set_heat_cells(ModelRc::new(VecModel::from(heat)));

    // 区间标题 / 图例 / 翻页可用性都随视图真实变化
    let period = if gran == 0 {
        week_label(&cells)
    } else if gran == 1 {
        match cells.first() {
            Some(c) if c.label.len() >= 7 => {
                format!("{} 年 {} 月", &c.label[..4], &c.label[5..7])
            }
            _ => String::new(),
        }
    } else {
        match cells.first() {
            Some(c) if c.label.len() >= 4 => format!("{} 年", &c.label[..4]),
            _ => String::new(),
        }
    };
    let legend = match gran {
        1 => format!("{} {} 天，每格一天", if back == 0 { "本月" } else { "该月" }, days),
        2 => format!("{} {} 天，每格一天", period, days),
        _ => format!("{} 7 天，每格一天", if back == 0 { "本周" } else { "该周" }),
    };
    app.set_heat_period(period.clone().into());
    app.set_heat_legend(legend.into());
    app.set_heat_week_start(week_start);
    app.set_heat_can_left(back < max_back);
    app.set_heat_can_right(back > 0);
    app.set_heat_summary(format!("{} 共 {} · {} 次", period, fmt_span(sum_ms), sum_plays).into());

    if state.borrow().auto.is_some() {
        let ms = t0.elapsed().as_secs_f32() * 1000.0;
        dlog(&format!("STATS_SYNC plays={plays} tops={} cells={} ms={ms:.1}", tops.len(), cells.len()));
    }
}

/// 详情页窗口（专辑 / 艺人 / 歌单内部的曲目列表）
fn sync_detail(app: &AppWindow, state: &Rc<RefCell<AppState>>) {
    let scroll = (-app.get_scroll_detail()).max(0.0);
    let mut guard = state.borrow_mut();
    let s = &mut *guard;
    let total = s.detail.total;
    if total == 0 {
        if s.detail.model.row_count() > 0 {
            s.detail.model.clear();
            s.detail.rows.clear();
            s.detail.start = usize::MAX;
            app.set_detail_start(0);
        }
        return;
    }
    let (start, vis_first, vis_len) = window_range(scroll, total, CELL_H, 1);
    let len = window_len(1).min(total - start);
    if s.detail.start == start && s.detail.rows.len() == len {
        return;
    }
    let rows = fetch_rows(&s.db, &s.detail, &s.fav, &s.search_q, start, len);
    if rows.is_empty() {
        return;
    }
    apply_rows(&mut s.detail, start, rows, s.current_id, &s.covers, &s.selected, (vis_first, vis_len));
    app.set_detail_start(start as i32);
}

/// 某路由的列表元数据：模式 / 总数 / 播放队列 / 整表缓存（小列表直接缓存）
fn route_meta(state: &Rc<RefCell<AppState>>, route: i32) -> Option<(i32, usize, Vec<i64>, Vec<RowData>)> {
    let s = state.borrow();
    let db = &s.db;
    let sort = |r: i32| s.sorts[sort_idx(r)];
    let dir = |r: i32| s.sort_desc[sort_idx(r)];
    Some(match route {
        0 => (0, db.track_count(), db.all_ids_sorted(sort(0), dir(0)), Vec::new()),
        1 => (1, db.album_count(), Vec::new(), Vec::new()),
        2 => (2, db.artist_count(), Vec::new(), Vec::new()),
        3 => {
            let cache: Vec<RowData> =
                db.playlists_sorted(sort(3), dir(3)).into_iter().map(playlist_to_row).collect();
            let n = cache.len();
            (3, n, Vec::new(), cache)
        }
        4 => (4, db.favorite_count(), db.favorite_ids(), Vec::new()),
        5 => {
            let q = s.search_q.clone();
            let ids = db
                .search_page_sorted(&q, sort(5), dir(5), 0, SEARCH_LIMIT)
                .into_iter()
                .map(|t| t.id)
                .collect();
            (5, db.search_count(&q), ids, Vec::new())
        }
        9 => {
            // 标签页：列全库曲目（匹配与写回，不播放）
            let ids = db.all_ids_sorted(sort(9), dir(9));
            let n = ids.len();
            (0, n, ids, Vec::new())
        }
        _ => return None,
    })
}

/// 遮盖到 85% 时预取目标路由：元数据 + 该页当前滚动位置对应的窗口行（落点帧零查库）
fn prepare_route(app: &AppWindow, state: &Rc<RefCell<AppState>>, route: i32) -> Option<StagedRoute> {
    let (mode, total, all_ids, cache) = route_meta(state, route)?;
    let scroll = (-page_scroll(app, route)).max(0.0);
    let (start, _, _) = window_range(scroll, total, route_cell_h(route), route_cols(route));
    let len = if total == 0 {
        0
    } else {
        window_len(route_cols(route)).min(total - start)
    };
    let rows = if len == 0 {
        Vec::new()
    } else {
        let s = state.borrow();
        fetch_rows_by(
            &s.db,
            mode,
            !cache.is_empty() || mode == 3,
            &cache,
            &s.fav,
            &s.search_q,
            s.sorts[sort_idx(route)],
            s.sort_desc[sort_idx(route)],
            start,
            len,
        )
    };
    Some(StagedRoute { route, mode, total, all_ids, cache, start, rows })
}

/// 切换浏览页：按页面的数据源重设列表（切页发生在遮罩全遮时）
fn enter_route(app: &AppWindow, state: &Rc<RefCell<AppState>>, route: i32) {
    // 每次进入页面都刷新左侧导航的数量（收藏/歌单/历史会变）
    sync_nav(app, state);
    if route == 9 {
        // 标签页的勾选数（只用于限定批量匹配范围）
        let n = state.borrow().selected.len();
        app.set_tag_checked(n as i32);
    }
    if route == 8 {
        sync_detail(app, state);
        return;
    }
    if route == 10 {
        sync_stats(app, state);
        return;
    }
    if route > 5 && route != 9 {
        return;
    }
    // 落点前预取过就直接用，省掉落点帧的查库
    let staged = state.borrow_mut().nav_stage.take().filter(|x| x.route == route);
    let (mode, total, all_ids, cache, pre) = match staged {
        Some(sg) => (sg.mode, sg.total, sg.all_ids, sg.cache, Some((sg.start, sg.rows))),
        None => match route_meta(state, route) {
            Some((m, t, i, c)) => (m, t, i, c, None),
            None => return,
        },
    };
    {
        let mut s = state.borrow_mut();
        s.list.reset(mode, total, all_ids, cache);
        s.list.sort = s.sorts[sort_idx(route)];
        s.list.desc = s.sort_desc[sort_idx(route)];
    }
    app.set_rows_total(total as i32);
    let mut use_pre = false;
    if let Some((start, rows)) = pre {
        if !rows.is_empty() {
            let scroll = (-page_scroll(app, route)).max(0.0);
            let (_, vis_first, vis_len) = window_range(scroll, total, route_cell_h(route), route_cols(route));
            let mut guard = state.borrow_mut();
            let s = &mut *guard;
            apply_rows(&mut s.list, start, rows, s.current_id, &s.covers, &s.selected, (vis_first, vis_len));
            app.set_rows_start(start as i32);
            use_pre = true;
        }
    }
    if !use_pre {
        app.set_rows_start(0);
        sync_browse(app, state);
    }
    sync_sort_ui(app, state, route);
}

/// 搜索框每次输入都重查（模糊匹配，限 SEARCH_LIMIT 条）
fn reload_search(app: &AppWindow, state: &Rc<RefCell<AppState>>) {
    if app.get_route() != 5 {
        return;
    }
    let (ids, count) = {
        let s = state.borrow();
        let ids = s
            .db
            .search_page_sorted(&s.search_q, s.sorts[5], s.sort_desc[5], 0, SEARCH_LIMIT)
            .into_iter()
            .map(|t| t.id)
            .collect();
        (ids, s.db.search_count(&s.search_q))
    };
    {
        let mut s = state.borrow_mut();
        s.list.reset(5, count, ids, Vec::new());
        s.list.sort = s.sorts[5];
        s.list.desc = s.sort_desc[5];
    }
    app.set_rows_total(count as i32);
    app.set_rows_start(0);
    sync_browse(app, state);
}

fn row_at_browse(state: &Rc<RefCell<AppState>>, abs: usize) -> Option<RowData> {
    let s = state.borrow();
    if abs >= s.list.start && abs < s.list.start + s.list.rows.len() {
        return Some(s.list.rows[abs - s.list.start].clone());
    }
    fetch_rows(&s.db, &s.list, &s.fav, &s.search_q, abs, 1).into_iter().next()
}

fn row_at_detail(state: &Rc<RefCell<AppState>>, abs: usize) -> Option<RowData> {
    let s = state.borrow();
    if abs >= s.detail.start && abs < s.detail.start + s.detail.rows.len() {
        return Some(s.detail.rows[abs - s.detail.start].clone());
    }
    s.detail.cache.get(abs).cloned()
}

/// 浏览页一行：歌曲→播放（并把整页作为队列），专辑/艺人/歌单→进详情
fn activate_browse(app: &AppWindow, state: &Rc<RefCell<AppState>>, abs: usize) {
    let Some(row) = row_at_browse(state, abs) else {
        return;
    };
    match row.sel.clone() {
        Sel::Track(id) => {
            let ids = state.borrow().list.all_ids.clone();
            if ids.len() > 1 {
                state.borrow_mut().queue.sync_ids(ids);
            }
            state.borrow_mut().now_origin = app.get_route();
            play_track(app, state, id, 0.0, true);
        }
        other => open_detail(app, state, other),
    }
}

fn activate_detail(app: &AppWindow, state: &Rc<RefCell<AppState>>, abs: usize) {
    let (sel, ids) = {
        let s = state.borrow();
        (row_at_detail(state, abs).map(|r| r.sel), s.detail.all_ids.clone())
    };
    let Some(Sel::Track(id)) = sel else {
        return;
    };
    if ids.len() > 1 {
        state.borrow_mut().queue.sync_ids(ids);
    }
    state.borrow_mut().now_origin = 8;
    play_track(app, state, id, 0.0, true);
}

/// 取某个列表行指向的曲目 id（浏览页 / 详情页）
fn row_track_id(state: &Rc<RefCell<AppState>>, abs: usize, from_detail: bool) -> Option<i64> {
    let row = if from_detail {
        row_at_detail(state, abs)
    } else {
        row_at_browse(state, abs)
    };
    match row {
        Some(RowData { sel: Sel::Track(id), .. }) => Some(id),
        _ => None,
    }
}

/// 右键菜单打开：只记目标曲目与行几何，菜单位置完全由行决定
fn open_row_menu(
    app: &AppWindow,
    state: &Rc<RefCell<AppState>>,
    abs: usize,
    from_detail: bool,
    right_x: f32,
    row_y: f32,
    row_h: f32,
) {
    let Some(id) = row_track_id(state, abs, from_detail) else {
        return;
    };
    let in_playlist = from_detail && detail_playlist(state).is_some();
    {
        let mut s = state.borrow_mut();
        s.menu_id = Some(id);
        s.menu_from_detail = from_detail;
    }
    app.set_menu_remove_label(if in_playlist { "从歌单移除" } else { "从曲库移除" }.into());
    app.set_menu_right_x(right_x);
    app.set_menu_row_y(row_y);
    app.set_menu_row_h(row_h);
    app.set_menu_open(true);
    dlog(&format!(
        "MENU_OPEN track={id} detail={from_detail} x={right_x:.0} y={row_y:.0} h={row_h:.0}"
    ));
}

/// 单击专辑名：跳到该专辑的详情列表
fn jump_to_album(app: &AppWindow, state: &Rc<RefCell<AppState>>, abs: usize, from_detail: bool) {
    let Some(id) = row_track_id(state, abs, from_detail) else {
        return;
    };
    let row = { state.borrow().db.track(id) };
    let Some(t) = row else {
        return;
    };
    if t.album.is_empty() {
        flash_status(app, "这首曲目没有专辑信息");
        return;
    }
    let origin = state.borrow().detail_origin;
    let route = app.get_route();
    open_detail(app, state, Sel::Album(t.album.clone(), t.artist.clone()));
    // 从详情页里再跳到别的详情：保留最初的来源页，返回不会原地打转
    if from_detail || route == 8 {
        state.borrow_mut().detail_origin = origin;
    }
    dlog(&format!("JUMP_ALBUM track={id} album={}", t.album));
}

/// 单击艺人名：跳到该艺人的详情列表。part 是被点的那一段（合作曲拆分后各自独立）
fn jump_to_artist(
    app: &AppWindow,
    state: &Rc<RefCell<AppState>>,
    abs: usize,
    part: i32,
    from_detail: bool,
) {
    let Some(id) = row_track_id(state, abs, from_detail) else {
        return;
    };
    let row = { state.borrow().db.track(id) };
    let Some(t) = row else {
        return;
    };
    let names = db::split_artists(&t.artist);
    if names.is_empty() {
        flash_status(app, "这首曲目没有艺人信息");
        return;
    }
    let name = names
        .get(part.max(0) as usize)
        .cloned()
        .unwrap_or_else(|| names[0].clone());
    let origin = state.borrow().detail_origin;
    let route = app.get_route();
    open_detail(app, state, Sel::Artist(name.clone()));
    if from_detail || route == 8 {
        state.borrow_mut().detail_origin = origin;
    }
    dlog(&format!("JUMP_ARTIST track={id} part={part} artist={name}"));
}

/// 在资源管理器里定位曲目文件
fn locate_track_file(app: &AppWindow, state: &Rc<RefCell<AppState>>, id: i64) {
    let row = { state.borrow().db.track(id) };
    let Some(t) = row else {
        return;
    };
    if !std::path::Path::new(&t.path).exists() {
        flash_status(app, "文件不存在，可能已被移动");
        return;
    }
    if crate::shell::reveal_in_explorer(&t.path) {
        flash_status(app, "已在资源管理器中定位到文件");
    } else {
        flash_status(app, "无法在资源管理器中定位该文件");
    }
    dlog(&format!("LOCATE_FILE track={id} path={}", t.path));
}

/// 右键菜单「移除」：歌单内移除条目；其余场景从曲库移除记录（不删文件）
fn remove_track_from_context(app: &AppWindow, state: &Rc<RefCell<AppState>>, id: i64) {
    let from_detail = state.borrow().menu_from_detail;
    let pid = if from_detail { detail_playlist(state) } else { None };
    if let Some(pid) = pid {
        state.borrow().db.remove_from_playlist(pid, id);
        reload_playlist_detail(app, state);
        flash_status(app, "已从歌单移除");
        dlog(&format!("MENU_REMOVE track={id} playlist={pid}"));
        return;
    }
    let removed_path = state.borrow().db.track(id).map(|t| t.path);
    if state.borrow().db.delete_track(id).is_err() {
        flash_status(app, "移除失败");
        return;
    }
    if let Some(path) = &removed_path {
        dlog(&format!("LIB_REMOVE path={path}"));
    }
    {
        let mut s = state.borrow_mut();
        s.fav.remove(&id);
        s.selected.remove(&id);
    }
    let route = app.get_route();
    if route == 8 {
        let sel = state.borrow().detail_sel.clone();
        let origin = state.borrow().detail_origin;
        if let Some(sel) = sel {
            open_detail(app, state, sel);
            state.borrow_mut().detail_origin = origin;
        }
    } else {
        enter_route(app, state, route);
    }
    sync_nav(app, state);
    flash_status(app, "已从曲库移除");
    dlog(&format!("MENU_REMOVE track={id} library"));
}

/// 右键菜单动作分发：0 下一首 1 播放 2 加入队列 3 定位到文件 4 移除 5 添加到歌单
fn track_menu_action(app: &AppWindow, state: &Rc<RefCell<AppState>>, action: i32) {
    let id = { state.borrow().menu_id };
    let Some(id) = id else {
        return;
    };
    match action {
        0 => {
            state.borrow_mut().queue.insert_next(id);
            flash_status(app, "已设为下一首播放");
            dlog(&format!("MENU_NEXT track={id}"));
        }
        1 => {
            let (ids, from_detail) = {
                let s = state.borrow();
                if s.menu_from_detail {
                    (s.detail.all_ids.clone(), true)
                } else {
                    (s.list.all_ids.clone(), false)
                }
            };
            if ids.len() > 1 {
                state.borrow_mut().queue.sync_ids(ids);
            }
            state.borrow_mut().now_origin = if from_detail { 8 } else { app.get_route() };
            play_track(app, state, id, 0.0, true);
            dlog(&format!("MENU_PLAY track={id}"));
        }
        2 => {
            state.borrow_mut().queue.push_back(id);
            flash_status(app, "已加入播放队列");
            dlog(&format!("MENU_QUEUE_APPEND track={id}"));
        }
        3 => locate_track_file(app, state, id),
        4 => remove_track_from_context(app, state, id),
        5 => open_picker(app, state, id),
        _ => {}
    }
}

fn open_detail(app: &AppWindow, state: &Rc<RefCell<AppState>>, sel: Sel) {
    let is_playlist = matches!(&sel, Sel::Playlist(_));
    let sel_saved = sel.clone();
    let (title, sub, tracks) = {
        let s = state.borrow();
        let dsort = s.sorts[7];
        let ddesc = s.sort_desc[7];
        match sel {
            Sel::Album(album, artist) => {
                let tracks = s.db.album_tracks_sorted(&album, &artist, dsort, ddesc);
                let sub = if artist.is_empty() {
                    format!("专辑 · {} 首", tracks.len())
                } else {
                    format!("{artist} · {} 首", tracks.len())
                };
                (album, sub, tracks)
            }
            Sel::Artist(artist) => {
                let tracks = s.db.artist_tracks_sorted(&artist, dsort, ddesc);
                let sub = format!("艺人 · {} 首", tracks.len());
                (artist, sub, tracks)
            }
            Sel::Playlist(pid) => {
                let name = s
                    .db
                    .playlists()
                    .into_iter()
                    .find(|p| p.id == pid)
                    .map(|p| p.name)
                    .unwrap_or_else(|| "歌单".to_string());
                let tracks = s.db.playlist_tracks_sorted(pid, dsort, ddesc);
                let desc = s.db.playlist_desc(pid);
                let sub = if desc.is_empty() {
                    format!("歌单 · {} 首", tracks.len())
                } else {
                    format!("歌单 · {} 首 · {desc}", tracks.len())
                };
                (name, sub, tracks)
            }
            Sel::Track(_) => return,
        }
    };
    let origin = app.get_route();
    let cover;
    {
        let mut guard = state.borrow_mut();
        let s = &mut *guard;
        s.detail_sel = Some(sel_saved);
        let rows: Vec<RowData> = tracks.into_iter().map(|t| track_to_row(t, &s.fav)).collect();
        cover = rows.iter().find_map(|r| r.cover);
        let ids: Vec<i64> = rows
            .iter()
            .filter_map(|r| match r.sel {
                Sel::Track(id) => Some(id),
                _ => None,
            })
            .collect();
        let total = rows.len();
        s.detail.reset(0, total, ids, rows);
        s.detail.from_cache = true;
        s.detail.sort = s.sorts[7];
        s.detail.desc = s.sort_desc[7];
        s.detail_cover = cover;
        s.detail_origin = origin;
    }
    app.set_detail_title(title.clone().into());
    app.set_detail_sub(sub.into());
    app.set_detail_is_playlist(is_playlist);
    app.set_detail_total(state.borrow().detail.total as i32);
    app.set_detail_start(0);
    app.set_scroll_detail(0.0);
    app.set_detail_cover(slint::Image::default());
    app.set_detail_has_cover(cover.is_some());
    if let Some(h) = cover {
        let got = state.borrow().covers.get(h, covers::HERO_PX);
        match got {
            Some(buf) => app.set_detail_cover(slint::Image::from_rgba8(buf)),
            None => state.borrow().covers.request(h, covers::HERO_PX),
        }
    }
    dlog(&format!("DETAIL_OPEN title={title} tracks={}", state.borrow().detail.total));
    nav_to(app, state, 8);
    sync_detail(app, state);
    sync_sort_ui(app, state, 8);
}

fn toggle_fav_at(app: &AppWindow, state: &Rc<RefCell<AppState>>, abs: usize, detail: bool) {
    let row = if detail {
        row_at_detail(state, abs)
    } else {
        row_at_browse(state, abs)
    };
    let Some(RowData { sel: Sel::Track(id), .. }) = row else {
        return;
    };
    let on = state.borrow().db.toggle_favorite(id);
    {
        let mut guard = state.borrow_mut();
        let s = &mut *guard;
        if on {
            s.fav.insert(id);
        } else {
            s.fav.remove(&id);
        }
        refresh_fav_flags(&mut s.list, &s.fav);
        refresh_fav_flags(&mut s.detail, &s.fav);
    }
    if state.borrow().current_id == Some(id) {
        app.set_is_fav(on);
    }
    flash_status(app, if on { "已收藏" } else { "已取消收藏" });
    if app.get_route() == 4 {
        enter_route(app, state, 4);
    }
    // 收藏数在左侧导航上要立刻更新
    sync_nav(app, state);
    dlog(&format!("FAV id={id} on={on} detail={detail}"));
}

// ---------------- P8：标签编辑 / 在线歌词 / 在线封面 / 批量 ----------------

enum WriteOp {
    Fields { title: String, artist: String, album: String, year: i32, track_no: i32 },
    Lyrics { text: Option<String>, synced: bool, sidecar: bool },
    Cover { bytes: Option<Vec<u8>> },
}

/// 标签页一次匹配的结果：只放在内存里，点保存才写盘。
/// 标签项、封面、歌词都来自同一次综合匹配，选中的是同一个候选。
#[derive(Clone, Debug, Default)]
struct PendingTag {
    /// 只有与库里不同时才带值，保存时用于写回
    title: Option<String>,
    artist: Option<String>,
    album: Option<String>,
    /// 手工改过的年份 / 音轨号（None = 没改）
    year: Option<i32>,
    track_no: Option<i32>,
    cover: Option<Vec<u8>>,
    cover_label: String,
    lyrics: Option<String>,
    lyrics_label: String,
    synced: bool,
    /// 综合匹配度，0–1
    score: f32,
}

fn file_stamp(path: &std::path::Path) -> (i64, i64) {
    let Ok(md) = std::fs::metadata(path) else {
        return (0, 0);
    };
    let mtime = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    (mtime, md.len() as i64)
}

fn image_from_bytes(raw: &[u8], px: u32) -> Option<slint::Image> {
    let img = image::load_from_memory(raw).ok()?;
    let thumb = img.thumbnail(px, px).to_rgba8();
    let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
        thumb.as_raw(),
        thumb.width(),
        thumb.height(),
    );
    Some(slint::Image::from_rgba8(buf))
}

fn invalidate_lists(state: &mut AppState) {
    state.list.start = usize::MAX;
    state.list.rows.clear();
    state.detail.start = usize::MAX;
    state.detail.rows.clear();
}

fn patch_selection(view: &mut ListView, selected: &std::collections::HashSet<i64>) {
    for i in 0..view.rows.len().min(view.model.row_count()) {
        let want = matches!(view.rows[i].sel, Sel::Track(id) if selected.contains(&id));
        if let Some(mut it) = view.model.row_data(i) {
            if it.is_selected != want {
                it.is_selected = want;
                view.model.set_row_data(i, it);
            }
        }
    }
}

/// 多选模式下点击行 = 切换勾选；返回 true 表示已消费本次点击。
fn toggle_select_at(app: &AppWindow, state: &Rc<RefCell<AppState>>, abs: usize) -> bool {
    if !state.borrow().select_mode {
        return false;
    }
    let Some(RowData { sel: Sel::Track(id), .. }) = row_at_browse(state, abs) else {
        return true;
    };
    let count = {
        let mut guard = state.borrow_mut();
        let s = &mut *guard;
        if !s.selected.remove(&id) {
            s.selected.insert(id);
        }
        patch_selection(&mut s.list, &s.selected);
        patch_selection(&mut s.detail, &s.selected);
        s.selected.len()
    };
    app.set_sel_count(count as i32);
    true
}

/// 该曲目是否仍被播放器占用（文件句柄打开中，写回不安全）。
fn playing_guard(state: &AppState, id: i64) -> Option<String> {
    if state.current_id == Some(id) && state.engine.is_some() {
        Some("该曲目仍在播放器中，请先切到其他曲目再写回".into())
    } else {
        None
    }
}

/// 设置页里的源开关（默认开启）。
fn source_on(state: &Rc<RefCell<AppState>>, key: &str) -> bool {
    state.borrow().db.setting(key).map(|v| v != "0").unwrap_or(true)
}

/// 编辑器当前曲目，且不能是播放中的文件；被拒时把原因写到状态栏。
fn writable_id(app: &AppWindow, state: &Rc<RefCell<AppState>>) -> Option<i64> {
    let s = state.borrow();
    let id = s.editing?;
    if let Some(msg) = playing_guard(&s, id) {
        app.set_tag_status(msg.clone().into());
        flash_status(app, &msg);
        dlog(&format!("TAG_WRITE_BLOCK id={id} reason=playing"));
        return None;
    }
    Some(id)
}

fn open_tag_editor(app: &AppWindow, state: &Rc<RefCell<AppState>>, id: i64) {
    // 注意：这里必须先把 borrow 的结果取出来再 let-else，
    // 否则 let-else 会把 Ref 的临时值延长到整个函数，后面 borrow_mut 直接 panic
    let row = { state.borrow().db.track(id) };
    let Some(t) = row else {
        return;
    };
    {
        let mut s = state.borrow_mut();
        s.editing = Some(id);
    }
    app.set_tag_open(true);
    app.set_tag_busy(true);
    app.set_tag_status("正在读取内嵌歌词与封面…".into());
    app.set_tag_file(t.path.clone().into());
    app.set_tag_field_title(t.title.clone().into());
    app.set_tag_field_artist(t.artist.clone().into());
    app.set_tag_field_album(t.album.clone().into());
    app.set_tag_field_year(if t.year > 0 { t.year.to_string() } else { String::new() }.into());
    app.set_tag_field_track(
        if t.track_no > 0 { t.track_no.to_string() } else { String::new() }.into(),
    );
    app.set_tag_lyrics("".into());
    app.set_tag_has_lyrics(false);
    app.set_tag_cover(slint::Image::default());
    app.set_tag_has_cover(false);
    app.set_tag_tab(0);

    let tx = state.borrow().meta_tx.clone();
    let path = t.path.clone();
    std::thread::spawn(move || {
        let ev = metadata::read_meta(std::path::Path::new(&path))
            .map(|m| (id, m))
            .map_err(|e| format!("读取文件失败：{e}"));
        let _ = tx.send(MetaEvent::Editor(Box::new(ev)));
    });
    dlog(&format!("TAG_OPEN id={id} path={}", t.path));
}

/// 标签页左栏：先按数据库里的标签填好，再后台读内嵌歌词与封面。
fn load_tag_detail(app: &AppWindow, state: &Rc<RefCell<AppState>>, id: i64) {
    // 先在当前借用结束前取出需要的字段，避免 RefCell 重入
    let (row, note, pend) = {
        let s = state.borrow();
        let row = s.db.track(id);
        let pend = s.tag_pending.get(&id).cloned();
        let note = pend
            .as_ref()
            .map(|p| {
                let mut what: Vec<&str> = Vec::new();
                if p.title.is_some() {
                    what.push("标题");
                }
                if p.artist.is_some() {
                    what.push("艺人");
                }
                if p.album.is_some() {
                    what.push("专辑");
                }
                if p.year.is_some() {
                    what.push("年份");
                }
                if p.track_no.is_some() {
                    what.push("音轨号");
                }
                if p.cover.is_some() {
                    what.push("封面");
                }
                if p.lyrics.is_some() {
                    what.push("歌词");
                }
                let names = if what.is_empty() {
                    "无".to_string()
                } else {
                    what.join(" / ")
                };
                format!("已匹配 {:.2} · 待写回：{} · 勾选「覆盖」才会替换封面", p.score, names)
            })
            .unwrap_or_default();
        (row, note, pend)
    };
    let Some(t) = row else {
        clear_tag_detail(app);
        return;
    };
    // 左栏显示「匹配后待保存」的值，没有待保存项才显示磁盘上的标签
    let p = pend.as_ref();
    let title = p.and_then(|p| p.title.clone()).unwrap_or_else(|| t.title.clone());
    let artist = p.and_then(|p| p.artist.clone()).unwrap_or_else(|| t.artist.clone());
    let album = p.and_then(|p| p.album.clone()).unwrap_or_else(|| t.album.clone());
    app.set_tag_d_title(title.into());
    app.set_tag_d_artist(artist.into());
    app.set_tag_d_album(album.into());
    let year = p
        .and_then(|p| p.year)
        .map(|y| if y > 0 { y.to_string() } else { String::new() })
        .unwrap_or_else(|| if t.year > 0 { t.year.to_string() } else { String::new() });
    let track = p
        .and_then(|p| p.track_no)
        .map(|n| if n > 0 { n.to_string() } else { String::new() })
        .unwrap_or_else(|| {
            if t.track_no > 0 { t.track_no.to_string() } else { String::new() }
        });
    app.set_tag_d_year(year.into());
    app.set_tag_d_track(track.into());
    let pend_lyrics = p.and_then(|p| p.lyrics.clone());
    match &pend_lyrics {
        Some(text) => {
            app.set_tag_d_lyrics(first_lyric_line(text).into());
            app.set_tag_d_has_lyrics(!text.trim().is_empty());
        }
        None => {
            app.set_tag_d_lyrics("正在读取…".into());
            app.set_tag_d_has_lyrics(false);
        }
    }
    match p.and_then(|p| p.cover.as_deref()).and_then(|raw| image_from_bytes(raw, 320)) {
        Some(img) => {
            app.set_tag_d_cover(img);
            app.set_tag_d_has_cover(true);
        }
        None => {
            app.set_tag_d_cover(slint::Image::default());
            app.set_tag_d_has_cover(false);
        }
    }
    app.set_tag_d_note(note.into());

    let tx = state.borrow().meta_tx.clone();
    let path = t.path.clone();
    std::thread::spawn(move || {
        // 内嵌没有歌词时退回同目录 .lrc，左栏才能显示「歌词文件」模式写下的第一行
        let ev = metadata::read_meta(std::path::Path::new(&path))
            .map(|mut m| {
                if m.lyrics.as_deref().map_or(true, |s| s.trim().is_empty()) {
                    m.lyrics = metadata::read_sidecar_lyrics(std::path::Path::new(&path));
                }
                (id, m)
            })
            .map_err(|e| format!("读取文件失败：{e}"));
        let _ = tx.send(MetaEvent::TagDetail(Box::new(ev)));
    });
}

fn clear_tag_detail(app: &AppWindow) {
    app.set_tag_d_title("".into());
    app.set_tag_d_artist("".into());
    app.set_tag_d_album("".into());
    app.set_tag_d_year("".into());
    app.set_tag_d_track("".into());
    app.set_tag_d_lyrics("".into());
    app.set_tag_d_has_lyrics(false);
    app.set_tag_d_cover(slint::Image::default());
    app.set_tag_d_has_cover(false);
    app.set_tag_d_note("".into());
    app.set_tag_cover_overwrite(false);
}

/// 左栏标签项直接编辑：改动写进待保存，点「保存」才写盘。
/// idx：0 标题 / 1 艺人 / 2 专辑 / 3 年份 / 4 音轨号。
fn edit_tag_field(app: &AppWindow, state: &Rc<RefCell<AppState>>, idx: i32, text: String) {
    let Some(id) = ({ state.borrow().tag_detail_id }) else {
        return;
    };
    let Some(row) = ({ state.borrow().db.track(id) }) else {
        return;
    };
    let text = text.trim().to_string();
    let n = {
        let mut s = state.borrow_mut();
        {
            let p = s.tag_pending.entry(id).or_default();
            match idx {
                0 => {
                    p.title = if !text.is_empty() && title_key(&text) != title_key(&row.title) {
                        Some(text.clone())
                    } else {
                        None
                    }
                }
                1 => {
                    p.artist = if !text.is_empty() && norm_text(&text) != norm_text(&row.artist) {
                        Some(text.clone())
                    } else {
                        None
                    }
                }
                2 => {
                    p.album = if !text.is_empty() && norm_text(&text) != norm_text(&row.album) {
                        Some(text.clone())
                    } else {
                        None
                    }
                }
                3 => {
                    let y = text.parse::<i32>().unwrap_or(0).clamp(0, 9999);
                    p.year = if y != row.year { Some(y) } else { None };
                }
                4 => {
                    let t = text.parse::<i32>().unwrap_or(0).clamp(0, 9999);
                    p.track_no = if t != row.track_no { Some(t) } else { None };
                }
                _ => return,
            }
        }
        // 改回原值且没有封面/歌词时，清掉这条待保存，避免虚高
        if let Some(p) = s.tag_pending.get(&id) {
            if p.title.is_none()
                && p.artist.is_none()
                && p.album.is_none()
                && p.year.is_none()
                && p.track_no.is_none()
                && p.cover.is_none()
                && p.lyrics.is_none()
            {
                s.tag_pending.remove(&id);
            }
        }
        s.tag_pending.len()
    };
    app.set_tag_pending(n as i32);
    let name = match idx {
        0 => "标题",
        1 => "艺人",
        2 => "专辑",
        3 => "年份",
        4 => "音轨号",
        _ => "",
    };
    app.set_tag_page_status(format!("已改「{name}」，点「保存」写回").into());
    app.set_tag_d_note(format!("已改「{name}」· 待保存").into());
    dlog(&format!("TAG_FIELD_EDIT id={id} field={name} value={text} pending={n}"));
}

fn finish_written(
    id: i64,
    path: &std::path::Path,
    result: Result<(), String>,
    note: &str,
    covers_dir: &std::path::Path,
) -> Written {
    let mut w = Written {
        id,
        result,
        note: note.to_string(),
        meta: None,
        mtime: 0,
        size: 0,
        cover: None,
    };
    if w.result.is_ok() {
        let (mtime, size) = file_stamp(path);
        w.mtime = mtime;
        w.size = size;
        if let Ok(m) = metadata::read_meta(path) {
            if let Some(raw) = &m.cover {
                let h = covers::fnv64(raw);
                if covers::store_thumb(covers_dir, h, raw) {
                    w.cover = Some(h);
                }
            }
            w.meta = Some(m);
        }
    }
    w
}

fn write_ctx(
    state: &Rc<RefCell<AppState>>,
    id: i64,
) -> Option<(PathBuf, bool, PathBuf, Sender<MetaEvent>)> {
    let s = state.borrow();
    let t = s.db.track(id)?;
    Some((
        PathBuf::from(t.path),
        s.db.setting("tag.backup").map(|v| v != "0").unwrap_or(true),
        s.covers.dir().to_path_buf(),
        s.meta_tx.clone(),
    ))
}

fn spawn_write(state: &Rc<RefCell<AppState>>, id: i64, op: WriteOp, note: &str) {
    let Some((path, backup, covers_dir, tx)) = write_ctx(state, id) else {
        return;
    };
    let note = note.to_string();
    std::thread::spawn(move || {
        let res = match &op {
            WriteOp::Fields { title, artist, album, year, track_no } => {
                tagwrite::write_fields(&path, backup, title, artist, album, *year, *track_no)
            }
            WriteOp::Lyrics { text, synced, sidecar } => {
                let r = tagwrite::write_lyrics(&path, backup, text.as_deref(), *synced);
                if r.is_ok() && *sidecar {
                    if let Some(t) = text {
                        let _ = tagwrite::write_lrc_sidecar(&path, t);
                    }
                }
                r
            }
            WriteOp::Cover { bytes } => tagwrite::write_cover(&path, backup, bytes.as_deref()),
        };
        let w = finish_written(id, &path, res, &note, &covers_dir);
        let _ = tx.send(MetaEvent::Written(Box::new(w)));
    });
}

fn save_editor_fields(app: &AppWindow, state: &Rc<RefCell<AppState>>) {
    let id = {
        let s = state.borrow();
        let Some(id) = s.editing else {
            return;
        };
        if let Some(msg) = playing_guard(&s, id) {
            app.set_tag_status(msg.clone().into());
            dlog(&format!("TAG_SAVE_FAIL id={id} reason=playing"));
            return;
        }
        id
    };
    let title = app.get_tag_field_title().to_string();
    let artist = app.get_tag_field_artist().to_string();
    let album = app.get_tag_field_album().to_string();
    let year = app.get_tag_field_year().trim().parse::<i32>().unwrap_or(0);
    let track_no = app.get_tag_field_track().trim().parse::<i32>().unwrap_or(0);
    app.set_tag_busy(true);
    app.set_tag_status("正在写回…".into());
    dlog(&format!("TAG_SAVE id={id} title={title} artist={artist} album={album} year={year} track={track_no}"));
    spawn_write(
        state,
        id,
        WriteOp::Fields { title, artist, album, year, track_no },
        "标签已写回",
    );
}

/// 歌词编辑页读取结果
struct LyricsEditData {
    id: i64,
    /// 0 内嵌歌词 / 1 同目录 .lrc
    mode: i32,
    synced: bool,
    title: String,
    path: String,
    text: String,
}

/// 把歌词拆成「时间戳前缀 + 正文」逐行结构，供歌词编辑页逐行编辑。
fn split_lyric_lines(text: &str) -> Vec<(String, String)> {
    text.lines()
        .map(|line| {
            let s = line.trim_end();
            let mut ts = String::new();
            let mut rest = s;
            while rest.starts_with('[') {
                match rest.find(']') {
                    Some(i) => {
                        let inner = &rest[1..i];
                        let is_stamp = !inner.is_empty()
                            && inner
                                .chars()
                                .all(|c| c.is_ascii_digit() || c == ':' || c == '.' || c == '-');
                        if !is_stamp {
                            break;
                        }
                        ts.push_str(&rest[..=i]);
                        rest = &rest[i + 1..];
                    }
                    None => break,
                }
            }
            (ts, rest.to_string())
        })
        .collect()
}

fn join_lyric_lines(lines: &[(String, String)]) -> String {
    lines
        .iter()
        .map(|(ts, t)| {
            let ts = ts.trim();
            if ts.is_empty() {
                t.clone()
            } else if ts.starts_with('[') {
                format!("{ts}{t}")
            } else {
                // 用户只敲了 00:12.34 这样的时间时补上括号，写回去仍是合法 LRC
                format!("[{ts}]{t}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn push_lyr_lines(app: &AppWindow, lines: &[(String, String)]) {
    let items: Vec<LyricLine> = lines
        .iter()
        .map(|(ts, t)| LyricLine { ts: ts.clone().into(), text: t.clone().into() })
        .collect();
    app.set_lyr_lines(ModelRc::from(Rc::new(VecModel::from(items))));
}

/// 后台读取指定来源的歌词，读完发 LyricsEdit。
fn spawn_lyrics_load(
    state: &Rc<RefCell<AppState>>,
    id: i64,
    mode: i32,
    title: String,
    path_s: String,
    path: PathBuf,
) {
    let tx = state.borrow().meta_tx.clone();
    std::thread::spawn(move || {
        let text = if mode == 1 {
            metadata::read_sidecar_lyrics(&path)
        } else {
            metadata::read_meta(&path).ok().and_then(|m| m.lyrics)
        }
        .unwrap_or_default();
        let synced = text.lines().any(|l| l.trim_start().starts_with('['));
        let _ = tx.send(MetaEvent::LyricsEdit(Box::new(Ok(LyricsEditData {
            id,
            mode,
            synced,
            title,
            path: path_s,
            text,
        }))));
    });
}

/// 打开独立歌词编辑页（只做歌词编辑）。有同名 .lrc 时默认用「歌词文件」模式。
fn open_lyrics_editor(app: &AppWindow, state: &Rc<RefCell<AppState>>, id: i64) {
    let Some(t) = ({ state.borrow().db.track(id) }) else {
        app.set_tag_page_status("曲目已不在曲库".into());
        return;
    };
    let mode = if metadata::read_sidecar_lyrics(std::path::Path::new(&t.path)).is_some() {
        1
    } else {
        0
    };
    {
        let mut s = state.borrow_mut();
        s.lyr_edit_id = Some(id);
        s.lyr_edit_mode = mode;
        s.lyr_edit_synced = false;
        s.lyr_edit_lines = Vec::new();
    }
    app.set_lyr_open(true);
    app.set_lyr_busy(true);
    app.set_lyr_mode(mode);
    app.set_lyr_title(t.title.clone().into());
    app.set_lyr_file(t.path.clone().into());
    app.set_lyr_status("正在读取歌词…".into());
    push_lyr_lines(app, &[]);
    spawn_lyrics_load(
        state,
        id,
        mode,
        t.title.clone(),
        t.path.clone(),
        PathBuf::from(&t.path),
    );
    dlog(&format!("LYR_EDIT_OPEN id={id} mode={mode}"));
}

/// 切换「内嵌歌词 / 歌词文件」：从该来源重新读取（未保存的修改会被丢弃）。
fn reload_lyrics_source(app: &AppWindow, state: &Rc<RefCell<AppState>>, mode: i32) {
    let (id, title, path_s) = {
        let s = state.borrow();
        let Some(id) = s.lyr_edit_id else { return };
        let Some(t) = s.db.track(id) else { return };
        (id, t.title.clone(), t.path.clone())
    };
    state.borrow_mut().lyr_edit_mode = mode;
    app.set_lyr_mode(mode);
    app.set_lyr_busy(true);
    app.set_lyr_status(
        if mode == 0 { "正在读取内嵌歌词…" } else { "正在读取同目录 .lrc…" }.into(),
    );
    spawn_lyrics_load(state, id, mode, title, path_s.clone(), PathBuf::from(path_s));
    dlog(&format!("LYR_EDIT_MODE id={id} mode={mode}"));
}

/// 保存歌词：内嵌模式写回标签，歌词文件模式写同目录 .lrc（不动内嵌）。
fn save_lyrics_page(app: &AppWindow, state: &Rc<RefCell<AppState>>) {
    let (id, mode, synced, text) = {
        let s = state.borrow();
        let Some(id) = s.lyr_edit_id else { return };
        (id, s.lyr_edit_mode, s.lyr_edit_synced, join_lyric_lines(&s.lyr_edit_lines))
    };
    let Some((path, backup, covers_dir, tx)) = write_ctx(state, id) else {
        return;
    };
    app.set_lyr_busy(true);
    app.set_lyr_status("正在保存…".into());
    dlog(&format!("LYR_EDIT_SAVE id={id} mode={mode} bytes={}", text.len()));
    std::thread::spawn(move || {
        let res = if mode == 0 {
            tagwrite::write_lyrics(&path, backup, Some(&text), synced)
        } else {
            tagwrite::write_lrc_sidecar(&path, &text).map(|_| ())
        };
        let note = match &res {
            Ok(()) => {
                if mode == 0 {
                    "歌词已写回内嵌标签".to_string()
                } else {
                    "歌词已保存到同目录 .lrc".to_string()
                }
            }
            // 把真实原因带给用户（目录只读、文件被占用等）
            Err(e) => format!("保存歌词失败：{e}"),
        };
        let mut w = finish_written(id, &path, res, &note, &covers_dir);
        if w.result.is_ok() {
            // 歌词文件模式下数据库也要记这份歌词，播放页才不会退回旧的内嵌内容
            if let Some(m) = &mut w.meta {
                m.lyrics = Some(text.clone());
            }
        }
        let _ = tx.send(MetaEvent::Written(Box::new(w)));
    });
}

/// 标签页只展示歌词的第一行（完整歌词在独立的歌词编辑页里看）。
fn first_lyric_line(text: &str) -> String {
    strip_lrc(text)
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .to_string()
}

/// 去掉 LRC 时间戳，用于纯文本预览。
fn strip_lrc(text: &str) -> String {
    let mut out = String::new();
    for line in text.lines() {
        let mut rest = line.trim_start();
        // 行首的元数据 / 时间戳整块去掉
        while rest.starts_with('[') {
            match rest.find(']') {
                Some(i) => rest = rest[i + 1..].trim_start(),
                None => break,
            }
        }
        // 逐字歌词在正文里还夹着时间戳（如 [00:20.664]），一并去掉
        let chars: Vec<char> = rest.chars().collect();
        let mut clean = String::new();
        let mut i = 0;
        while i < chars.len() {
            if chars[i] == '[' {
                if let Some(j) = chars[i + 1..].iter().position(|c| *c == ']') {
                    let inner: String = chars[i + 1..i + 1 + j].iter().collect();
                    let is_stamp = !inner.is_empty()
                        && inner
                            .chars()
                            .all(|c| c.is_ascii_digit() || c == ':' || c == '.' || c == '-');
                    if is_stamp {
                        i += j + 2;
                        continue;
                    }
                }
            }
            clean.push(chars[i]);
            i += 1;
        }
        out.push_str(clean.trim_end());
        out.push('\n');
    }
    out.trim().to_string()
}

fn spawn_lrc_search(
    state: &Rc<RefCell<AppState>>,
    title: String,
    artist: String,
    album: String,
) {
    let tx = state.borrow().meta_tx.clone();
    std::thread::spawn(move || {
        let r = online::search_lyrics(&title, &artist, &album);
        let _ = tx.send(MetaEvent::Lrc(r));
    });
}

fn spawn_caa_search(state: &Rc<RefCell<AppState>>, title: String, artist: String) {
    let tx = state.borrow().meta_tx.clone();
    let (use_itunes, use_caa) = (
        source_on(state, "net.itunes"),
        source_on(state, "net.coverart"),
    );
    std::thread::spawn(move || {
        let r = online::search_covers(&title, &artist, 12, use_itunes, use_caa);
        let _ = tx.send(MetaEvent::Caa(r));
    });
}

/// 把 WinHTTP / HTTP 的原始错误翻译成一句人话，原始信息仍写诊断日志
fn human_net_error(e: &str) -> String {
    if e.contains("12002") {
        "请求超时：当前网络访问该源过慢或被限速".into()
    } else if e.contains("12007") {
        "DNS 解析失败：当前网络无法解析该源域名".into()
    } else if e.contains("12029") || e.contains("12030") || e.contains("12006") {
        "无法连接到该源：当前网络无法访问".into()
    } else if e.contains("12175") {
        "TLS 握手失败：该源的证书可能被当前网络拦截".into()
    } else if e.contains("HTTP 503") {
        "该源暂时不可用（HTTP 503），稍后再试".into()
    } else if e.contains("HTTP 404") {
        "该源没有这条记录（HTTP 404）".into()
    } else {
        e.to_string()
    }
}

fn norm_text(s: &str) -> String {
    s.chars()
        .flat_map(|c| c.to_lowercase())
        .filter(|c| c.is_alphanumeric())
        .collect()
}

/// 字符二元组 Dice 系数（0–1）。
fn dice(a: &str, b: &str) -> f32 {
    let a = norm_text(a);
    let b = norm_text(b);
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    if a == b {
        return 1.0;
    }
    let ac: Vec<char> = a.chars().collect();
    let bc: Vec<char> = b.chars().collect();
    if ac.len() < 2 || bc.len() < 2 {
        return 0.0;
    }
    let mut map: std::collections::HashMap<(char, char), i32> = std::collections::HashMap::new();
    for w in ac.windows(2) {
        *map.entry((w[0], w[1])).or_insert(0) += 1;
    }
    let mut inter = 0;
    for w in bc.windows(2) {
        if let Some(v) = map.get_mut(&(w[0], w[1])) {
            if *v > 0 {
                *v -= 1;
                inter += 1;
            }
        }
    }
    let total = (ac.len() - 1 + bc.len() - 1) as f32;
    2.0 * inter as f32 / total
}

// ---------------- 综合匹配打分 ----------------
//
// 只比歌名会把「同名不同版本」选进来（例如库里是张远《晚婚》，原唱李宗盛）。
// 这里同时看标题、艺人、时长与版本标记：艺人不同或版本标记不一致会被压到阈值以下，
// 时长是区分版本最强的信号。

/// 版本标记位：命中这些词说明候选不是同一录音版本。
const VF_LIVE: u32 = 1 << 0;
const VF_REMASTER: u32 = 1 << 1;
const VF_NEW: u32 = 1 << 2;
const VF_ACOUSTIC: u32 = 1 << 3;
const VF_INSTRUMENTAL: u32 = 1 << 4;
const VF_REMIX: u32 = 1 << 5;
const VF_DEMO: u32 = 1 << 6;
const VF_KARAOKE: u32 = 1 << 7;
const VF_ANY: u32 = VF_LIVE
    | VF_REMASTER
    | VF_NEW
    | VF_ACOUSTIC
    | VF_INSTRUMENTAL
    | VF_REMIX
    | VF_DEMO
    | VF_KARAOKE;

fn version_flags(s: &str) -> u32 {
    let low = s.to_lowercase();
    let words: Vec<&str> = low
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let has_w = |w: &str| words.iter().any(|x| *x == w);
    let has_c = |c: &str| low.contains(c);
    let mut f = 0;
    if has_w("live") || has_c("现场") || has_c("演唱会") || has_w("concert") || has_w("unplugged") {
        f |= VF_LIVE;
    }
    if has_w("remaster") || has_w("remastered") || has_c("重制") || has_c("母带") {
        f |= VF_REMASTER;
    }
    if has_c("新版") || has_c("重新录制") || has_c("重录") {
        f |= VF_NEW;
    }
    if has_w("acoustic") || has_c("不插电") {
        f |= VF_ACOUSTIC;
    }
    if has_w("instrumental") || has_w("inst") || has_c("伴奏") || has_c("纯音乐") {
        f |= VF_INSTRUMENTAL;
    }
    if has_w("remix") || has_c("混音") {
        f |= VF_REMIX;
    }
    if has_w("demo") || has_c("小样") {
        f |= VF_DEMO;
    }
    if has_w("karaoke") || has_c("卡拉") {
        f |= VF_KARAOKE;
    }
    f
}

/// 标题比较用的键：去掉括号内容与版本词，只留歌名本身。
/// 否则「晚婚 (Live)」会被算成跟「晚婚」只有 0.33 相似，正确版本反而被拒。
fn title_key(s: &str) -> String {
    let mut out = String::new();
    let mut depth = 0i32;
    for c in s.chars() {
        match c {
            '(' | '（' | '[' | '【' | '{' => depth += 1,
            ')' | '）' | ']' | '】' | '}' => depth = (depth - 1).max(0),
            _ if depth <= 0 => out.push(c),
            _ => {}
        }
    }
    let mut low = out.to_lowercase();
    for w in [
        "live", "现场", "演唱会", "concert", "unplugged", "remaster", "remastered", "重制",
        "母带", "新版", "重新录制", "重录", "acoustic", "不插电", "instrumental", "伴奏",
        "纯音乐", "remix", "混音", "demo", "小样", "karaoke", "卡拉",
    ] {
        low = low.replace(w, " ");
    }
    norm_text(&low)
}

/// 艺人相似度。合作曲写法常是「A / B」，一方包含另一方时给高分。
fn artist_score(a: &str, b: &str) -> f32 {
    let na = norm_text(a);
    let nb = norm_text(b);
    if na.is_empty() || nb.is_empty() {
        return 0.5;
    }
    if na == nb {
        return 1.0;
    }
    let d = dice(a, b);
    if na.contains(&nb) || nb.contains(&na) {
        d.max(0.9)
    } else {
        d
    }
}

/// 时长相似度（秒）。返回 (分数, 两边时长是否都已知)。
fn duration_score(cand: f64, local: f64) -> (f32, bool) {
    if cand <= 0.0 || local <= 0.0 {
        return (0.5, false);
    }
    let diff = (cand - local).abs();
    let s = if diff <= 2.0 {
        1.0
    } else if diff <= 5.0 {
        0.9
    } else if diff <= 10.0 {
        0.7
    } else if diff <= 20.0 {
        0.4
    } else if diff <= 30.0 {
        0.15
    } else {
        0.0
    };
    (s, true)
}

/// 综合匹配打分：标题 + 艺人 + 时长 + 版本标记（0–1）。
fn cand_score(row: &db::TrackRow, title: &str, artist: &str, album: &str, duration: f64) -> f32 {
    let t = dice(&title_key(title), &title_key(&row.title));
    let a = artist_score(artist, &row.artist);
    let (d, dur_known) = duration_score(duration, row.duration);
    let local_v = version_flags(&format!("{} {}", row.title, row.album));
    let cand_v = version_flags(&format!("{title} {artist} {album}"));
    let v = if local_v == cand_v {
        1.0
    } else if cand_v != 0 && local_v == 0 {
        0.1
    } else if local_v != 0 && cand_v == 0 {
        0.35
    } else {
        0.45
    };
    let mut score = t * 0.34 + a * 0.34 + d * 0.24 + v * 0.08;
    // 同名不同艺人：几乎肯定是别的版本 / 翻唱 / 原唱，直接压到阈值以下
    if a < 0.45 {
        score *= 0.35;
    } else if a < 0.72 {
        score *= 0.80;
    }
    // 时长差太多：不是同一录音
    if dur_known && d <= 0.2 {
        score *= 0.55;
    }
    // 版本标记只在时长对不上（或时长未知）时作为否决信号：
    // 时长几乎一致时，标题少了 Live/新版 等后缀往往只是叫法不同。
    let same_len = dur_known && d >= 0.9;
    if !same_len {
        if local_v == 0 && (cand_v & VF_ANY) != 0 {
            score *= 0.5;
        }
        if local_v != 0 && cand_v == 0 {
            score *= 0.7;
        }
    }
    score.clamp(0.0, 1.0)
}

fn match_score(h: &online::LrcHit, row: &db::TrackRow) -> f32 {
    let artist = if h.artist.trim().is_empty() { &h.album } else { &h.artist };
    cand_score(row, &h.title, artist, &h.album, h.duration)
}

fn start_batch(app: &AppWindow, state: &Rc<RefCell<AppState>>) {
    let (ids, threshold, db, tx, current, backup, exp_on) = {
        let s = state.borrow();
        let mut ids: Vec<i64> = s.selected.iter().copied().collect();
        ids.sort_unstable();
        (
            ids,
            app.get_batch_threshold(),
            s.db.clone(),
            s.meta_tx.clone(),
            s.current_id,
            s.db.setting("tag.backup").map(|v| v != "0").unwrap_or(true),
            s.db.setting("net.exp").map(|v| v == "1").unwrap_or(false),
        )
    };
    if ids.is_empty() {
        app.set_batch_status("先勾选曲目".into());
        return;
    }
    let cancel = Arc::new(AtomicBool::new(false));
    {
        let mut s = state.borrow_mut();
        s.batch_cancel = Some(cancel.clone());
    }
    app.set_batch_running(true);
    app.set_batch_progress(0.0);
    app.set_batch_status("开始匹配…".into());
    dlog(&format!(
        "TAG_BATCH_START n={} threshold={threshold:.2}",
        ids.len()
    ));

    std::thread::spawn(move || {
        let total = ids.len();
        let mut write = 0usize;
        let mut skip = 0usize;
        let mut cand = 0usize;
        for (i, id) in ids.iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let Some(row) = db.track(*id) else {
                skip += 1;
                continue;
            };
            let path = PathBuf::from(&row.path);
            let mut written = false;
            let mut notes: Vec<String> = Vec::new();
            let mode = if exp_on { 1 } else { 0 };
            if let Some(best) = best_lyrics(&row, mode, exp_on, None, &mut notes) {
                let score = best.score;
                if score >= threshold {
                    if Some(*id) == current {
                        skip += 1;
                    } else if !best.text.trim().is_empty()
                        && tagwrite::write_lyrics(&path, backup, Some(&best.text), best.synced).is_ok()
                    {
                        let (mt, sz) = file_stamp(&path);
                        let _ = db.update_track_file(
                            *id,
                            &row.title,
                            &row.artist,
                            &row.album,
                            row.year,
                            row.track_no,
                            mt,
                            sz,
                            None,
                            Some(&best.text),
                        );
                        write += 1;
                        written = true;
                    }
                }
            }
            if !written {
                if Some(*id) == current {
                    // 播放中的曲目已计过 skip，这里不重复计
                } else {
                    cand += 1;
                }
            }
            let _ = tx.send(MetaEvent::Batch {
                done: i + 1,
                total,
                write,
                skip,
                cand,
                finished: false,
            });
        }
        let _ = tx.send(MetaEvent::Batch { done: total, total, write, skip, cand, finished: true });
    });
}

// ---------------- 标签页（route 9）：匹配与写回 ----------------

/// 标签页当前选中的曲目（列表下标 → 曲目 id）
fn tag_selected_id(app: &AppWindow, state: &Rc<RefCell<AppState>>) -> Option<i64> {
    let abs = app.get_list_sel();
    if abs < 0 {
        return None;
    }
    match row_at_browse(state, abs as usize) {
        Some(RowData { sel: Sel::Track(id), .. }) => Some(id),
        _ => None,
    }
}

fn cn_score(h: &online::CnHit, row: &db::TrackRow) -> f32 {
    cand_score(row, &h.title, &h.artist, &h.album, h.duration)
}

/// 中文源候选按综合匹配度降序，只保留标题/艺人/时长有一定重合的
fn cn_ranked<'a>(cn: &'a online::CnSearch, row: &db::TrackRow) -> Vec<(&'a online::CnHit, f32)> {
    let mut v: Vec<(&online::CnHit, f32)> = cn
        .hits
        .iter()
        .map(|h| (h, cn_score(h, row)))
        .filter(|(_, s)| *s >= 0.45)
        .collect();
    v.sort_by(|a, b| b.1.total_cmp(&a.1));
    v
}

struct LyricCand {
    text: String,
    synced: bool,
    score: f32,
    label: String,
}

/// 歌词候选：0 只要 LRCLIB / 1 混合 / 2 只要中文实验源。
/// 混合时先问中文源，命中度高（>=0.8）就不再等 LRCLIB，避免中文歌被 45s 超时拖住。
fn best_lyrics(
    row: &db::TrackRow,
    mode: i32,
    exp_on: bool,
    pre: Option<&online::CnSearch>,
    notes: &mut Vec<String>,
) -> Option<LyricCand> {
    let mut cands: Vec<LyricCand> = Vec::new();
    if mode >= 1 && exp_on {
        let owned;
        let cn: &online::CnSearch = match pre {
            Some(c) => c,
            None => {
                owned = online::search_cn(&row.title, &row.artist, 6);
                &owned
            }
        };
        for n in &cn.notes {
            notes.push(n.clone());
        }
        // 最佳候选可能没有歌词（如单曲/纯音乐），按匹配度再试两条
        for (best, sc) in cn_ranked(cn, row).into_iter().take(3) {
            match online::fetch_cn_lyrics(best) {
                Ok(l) => {
                    cands.push(LyricCand {
                        text: l.text,
                        synced: l.synced,
                        score: sc,
                        label: best.source.to_string(),
                    });
                    break;
                }
                Err(e) => notes.push(format!("{}：{e}", best.source)),
            }
        }
    }
    let cn_strong = cands.iter().any(|c| c.score >= 0.8);
    if mode == 0 || (mode == 1 && !cn_strong) {
        match online::search_lyrics(&row.title, &row.artist, &row.album) {
            Ok(hits) => {
                if let Some(best) = hits
                    .iter()
                    .max_by(|a, b| match_score(a, row).total_cmp(&match_score(b, row)))
                {
                    let text = best.synced.clone().unwrap_or_else(|| best.plain.clone());
                    if !text.trim().is_empty() {
                        cands.push(LyricCand {
                            text,
                            synced: best.synced.is_some(),
                            score: match_score(best, row),
                            label: "LRCLIB".to_string(),
                        });
                    }
                }
            }
            Err(e) => notes.push(format!("LRCLIB：{e}")),
        }
    }
    cands.into_iter().max_by(|a, b| a.score.total_cmp(&b.score))
}

/// 综合匹配的最低接受分（批量自动选最优用）：低于它说明艺人/时长/版本对不上。
const MIN_MATCH_SCORE: f32 = 0.6;
/// 候选列表的最低展示分：70 分以上的候选都列出来（批量自动选最优仍用 MIN_MATCH_SCORE）。
const CAND_MIN_SCORE: f32 = 0.7;
/// 候选列表最多展示的条数
const CAND_MAX: usize = 8;

/// 综合匹配候选项：来自中文源或 LRCLIB，统一用 cand_score 打分。
/// 一条候选自带它的标签项、封面与歌词；用户确认哪条就用哪条的全部内容，
/// 封面不再另外按歌名/专辑名去别的接口搜，避免选出「不是这首歌」的封面。
#[derive(Clone)]
struct TagCand {
    title: String,
    artist: String,
    album: String,
    duration: f64,
    score: f32,
    /// 来源展示名：网易云 / QQ 音乐 / LRCLIB
    source: String,
    /// 这条候选自己的封面原图字节（LRCLIB 不提供封面）
    cover: Option<Vec<u8>>,
    cover_label: String,
    cn: Option<online::CnHit>,
    lrc: Option<online::LrcHit>,
}

/// 标签匹配源（在设置页选）：0 自动（中文源优先，中文源没结果再用 LRCLIB）/ 1 只用中文源 / 2 只用 LRCLIB。
const TAG_SOURCE_AUTO: i32 = 0;
const TAG_SOURCE_CN: i32 = 1;
const TAG_SOURCE_LRC: i32 = 2;

/// 从配置的源收集候选：同一套综合打分，按匹配度降序。
/// 只保留 >= CAND_MIN_SCORE 的前 CAND_MAX 条。
fn collect_cands(
    row: &db::TrackRow,
    source: i32,
    exp_on: bool,
) -> Result<(Vec<TagCand>, Vec<String>), String> {
    if source == TAG_SOURCE_CN && !exp_on {
        return Err("中文源已在设置里关闭：设置 → 在线歌词与封面源".to_string());
    }
    let mut notes: Vec<String> = Vec::new();
    let mut cands: Vec<TagCand> = Vec::new();

    let want_cn = source == TAG_SOURCE_CN || (source == TAG_SOURCE_AUTO && exp_on);
    if want_cn {
        let s = online::search_cn(&row.title, &row.artist, 6);
        notes.extend(s.notes.iter().cloned());
        for (hit, sc) in cn_ranked(&s, row) {
            cands.push(TagCand {
                title: hit.title.clone(),
                artist: hit.artist.clone(),
                album: hit.album.clone(),
                duration: hit.duration,
                score: sc,
                source: hit.source.to_string(),
                cover: None,
                cover_label: String::new(),
                cn: Some(hit.clone()),
                lrc: None,
            });
        }
    }
    // 自动模式下中文源已经有像样候选，就不再等可能超时的 LRCLIB
    let cn_ok = cands.iter().any(|c| c.score >= MIN_MATCH_SCORE);
    let want_lrc = source == TAG_SOURCE_LRC || (source == TAG_SOURCE_AUTO && !cn_ok);
    if want_lrc {
        match online::search_lyrics(&row.title, &row.artist, &row.album) {
            Ok(hits) => {
                for h in hits {
                    cands.push(TagCand {
                        title: h.title.clone(),
                        artist: h.artist.clone(),
                        album: h.album.clone(),
                        duration: h.duration,
                        score: match_score(&h, row),
                        source: "LRCLIB".to_string(),
                        cover: None,
                        cover_label: String::new(),
                        cn: None,
                        lrc: Some(h),
                    });
                }
            }
            Err(e) => notes.push(format!("LRCLIB：{e}")),
        }
    }

    cands.retain(|c| c.score >= CAND_MIN_SCORE);
    cands.sort_by(|a, b| b.score.total_cmp(&a.score));
    cands.truncate(CAND_MAX);
    if cands.is_empty() {
        let why = if notes.is_empty() {
            "没有找到候选".to_string()
        } else {
            format!("没有找到候选（{}）", notes.join("；"))
        };
        return Err(why);
    }
    Ok((cands, notes))
}

/// 并发取每条候选自己的封面（只取前 n 条）。LRCLIB 候选没有封面，保持 None。
fn fill_covers(cands: &mut [TagCand], n: usize) {
    let n = n.min(cands.len());
    if n == 0 {
        return;
    }
    let hits: Vec<Option<online::CnHit>> = cands[..n].iter().map(|c| c.cn.clone()).collect();
    let got: Vec<Option<Result<Vec<u8>, String>>> = std::thread::scope(|s| {
        let hs: Vec<_> = hits
            .into_iter()
            .map(|h| s.spawn(move || h.map(|hit| online::fetch_cn_cover(&hit))))
            .collect();
        hs.into_iter().map(|h| h.join().ok().flatten()).collect()
    });
    for (i, g) in got.into_iter().enumerate() {
        if let Some(Ok(bytes)) = g {
            let album = if cands[i].album.trim().is_empty() {
                "封面".to_string()
            } else {
                cands[i].album.clone()
            };
            cands[i].cover_label = format!("{} · {}", cands[i].source, album);
            cands[i].cover = Some(bytes);
        }
    }
}

/// 把一条候选变成待写回内容：标签项、封面、歌词全部取自这条候选本身。
fn cand_to_pending(row: &db::TrackRow, cand: &TagCand) -> (PendingTag, Vec<String>) {
    let mut p = PendingTag::default();
    let mut notes: Vec<String> = Vec::new();
    if !cand.title.trim().is_empty() && title_key(&cand.title) != title_key(&row.title) {
        p.title = Some(cand.title.clone());
    }
    if !cand.artist.trim().is_empty() && norm_text(&cand.artist) != norm_text(&row.artist) {
        p.artist = Some(cand.artist.clone());
    }
    if !cand.album.trim().is_empty() && norm_text(&cand.album) != norm_text(&row.album) {
        p.album = Some(cand.album.clone());
    }
    p.score = cand.score;
    // 封面直接用这条候选自己的图，不再按歌名/专辑名另搜
    if let Some(bytes) = &cand.cover {
        p.cover = Some(bytes.clone());
        p.cover_label = cand.cover_label.clone();
    }
    if let Some(lrc) = &cand.lrc {
        let text = lrc.synced.clone().unwrap_or_else(|| lrc.plain.clone());
        if !text.trim().is_empty() {
            p.lyrics = Some(text);
            p.synced = lrc.synced.is_some();
            p.lyrics_label = format!(
                "LRCLIB · {}",
                if p.synced { "同步歌词" } else { "纯文本歌词" }
            );
        }
    } else if let Some(hit) = &cand.cn {
        match online::fetch_cn_lyrics(hit) {
            Ok(l) => {
                p.lyrics = Some(l.text);
                p.synced = l.synced;
                p.lyrics_label = format!(
                    "{} · {}",
                    hit.source,
                    if l.synced { "同步歌词" } else { "纯文本歌词" }
                );
            }
            Err(e) => notes.push(format!("{}：{e}", hit.source)),
        }
    }
    (p, notes)
}

fn pending_note(cand: &TagCand, p: &PendingTag, notes: &[String]) -> String {
    let mut parts: Vec<String> = vec![
        format!("{} · {} · {}", cand.source, cand.artist, cand.title),
        format!("匹配度 {:.2}", p.score),
    ];
    let mut tags: Vec<&str> = Vec::new();
    if p.title.is_some() {
        tags.push("标题");
    }
    if p.artist.is_some() {
        tags.push("艺人");
    }
    if p.album.is_some() {
        tags.push("专辑");
    }
    if p.year.is_some() {
        tags.push("年份");
    }
    if p.track_no.is_some() {
        tags.push("音轨号");
    }
    if !tags.is_empty() {
        parts.push(format!("标签 {}", tags.join("/")));
    }
    if p.cover.is_some() {
        parts.push(format!(
            "封面：{}",
            if p.cover_label.is_empty() { "已找到" } else { p.cover_label.as_str() }
        ));
    }
    if p.lyrics.is_some() {
        parts.push(p.lyrics_label.clone());
    }
    if !notes.is_empty() {
        parts.push(notes.join("；"));
    }
    parts.push("未保存".to_string());
    parts.join(" · ")
}

/// 批量匹配用：取综合匹配度最高的一条候选并自动应用（不弹候选列表）。
fn match_tag_row(
    row: &db::TrackRow,
    source: i32,
    exp_on: bool,
) -> Result<(i64, PendingTag, String), String> {
    let (mut cands, _notes) = collect_cands(row, source, exp_on)?;
    let top = cands[0].score;
    if top < MIN_MATCH_SCORE {
        return Err(format!("最高候选匹配度 {top:.2}，艺人/时长/版本不符，已拒绝"));
    }
    fill_covers(&mut cands, 1);
    let best = cands[0].clone();
    let (p, notes) = cand_to_pending(row, &best);
    if p.title.is_none()
        && p.artist.is_none()
        && p.album.is_none()
        && p.cover.is_none()
        && p.lyrics.is_none()
    {
        let why = if notes.is_empty() {
            "候选与当前标签一致，且没有封面或歌词".to_string()
        } else {
            format!("候选与当前标签一致，且没有可写回内容（{}）", notes.join("；"))
        };
        return Err(why);
    }
    let note = pending_note(&best, &p, &notes);
    Ok((row.id, p, note))
}

fn start_tag_match(app: &AppWindow, state: &Rc<RefCell<AppState>>) {
    if app.get_tag_page_busy() {
        return;
    }
    let Some(id) = tag_selected_id(app, state) else {
        app.set_tag_page_status("先在列表里选一首歌".into());
        return;
    };
    let Some(row) = ({ state.borrow().db.track(id) }) else {
        app.set_tag_page_status("曲目已不在曲库".into());
        return;
    };
    let source = app.get_tag_source();
    let exp_on = app.get_cfg_exp_source();
    app.set_tag_page_busy(true);
    app.set_tag_page_status("正在匹配，稍后从候选里选一条…".into());
    let tx = state.borrow().meta_tx.clone();
    dlog(&format!(
        "TAG_MATCH_START id={id} source={source} exp={exp_on}"
    ));
    std::thread::spawn(move || {
        // 单曲匹配不再自动拍板：把候选连同各自的封面交给用户自己选
        let res = collect_cands(&row, source, exp_on).map(|(mut cands, _notes)| {
            fill_covers(&mut cands, CAND_MAX);
            (id, cands)
        });
        let _ = tx.send(MetaEvent::TagCands(Box::new(res)));
    });
}

/// 用户确认某条候选：标签项、封面、歌词都取自这条候选，只进内存。
fn apply_tag_cand(app: &AppWindow, state: &Rc<RefCell<AppState>>, sel: i32) {
    let (id, cand) = {
        let s = state.borrow();
        let Some(id) = s.tag_cand_id else { return };
        let Some(c) = s.tag_cands.get(sel.max(0) as usize).cloned() else {
            app.set_tag_page_status("这条候选已失效，重新匹配一次".into());
            return;
        };
        (id, c)
    };
    let Some(row) = ({ state.borrow().db.track(id) }) else {
        app.set_tag_page_status("曲目已不在曲库".into());
        return;
    };
    app.set_tag_cand_open(false);
    app.set_tag_page_busy(true);
    app.set_tag_page_status("正在应用所选候选…".into());
    dlog(&format!(
        "TAG_CAND_APPLY id={id} sel={sel} source={} title={} artist={} score={:.3}",
        cand.source, cand.title, cand.artist, cand.score
    ));
    let tx = state.borrow().meta_tx.clone();
    std::thread::spawn(move || {
        let (p, notes) = cand_to_pending(&row, &cand);
        let note = pending_note(&cand, &p, &notes);
        let _ = tx.send(MetaEvent::TagApplied(Box::new((id, p, note))));
    });
}

/// 标签页勾选一行：只决定「批量匹配跑哪些」，不影响保存范围。
fn toggle_tag_check(app: &AppWindow, state: &Rc<RefCell<AppState>>, abs: i32) {
    let Some(RowData { sel: Sel::Track(id), .. }) = row_at_browse(state, abs.max(0) as usize) else {
        return;
    };
    let count = {
        let mut g = state.borrow_mut();
        let s = &mut *g;
        if !s.selected.remove(&id) {
            s.selected.insert(id);
        }
        patch_selection(&mut s.list, &s.selected);
        s.selected.len()
    };
    app.set_tag_checked(count as i32);
    dlog(&format!("TAG_CHECK id={id} n={count}"));
}

/// 标签页全选 / 清空勾选
fn set_tag_check_all(app: &AppWindow, state: &Rc<RefCell<AppState>>, on: bool) {
    let count = {
        let mut g = state.borrow_mut();
        let s = &mut *g;
        if on {
            s.selected = s.list.all_ids.iter().copied().collect();
        } else {
            s.selected.clear();
        }
        patch_selection(&mut s.list, &s.selected);
        s.selected.len()
    };
    app.set_tag_checked(count as i32);
    dlog(&format!("TAG_CHECK_ALL on={on} n={count}"));
}

/// 表头复选框：有勾选就清空，没勾选就全选
fn toggle_tag_check_all(app: &AppWindow, state: &Rc<RefCell<AppState>>) {
    let on = state.borrow().selected.is_empty();
    set_tag_check_all(app, state, on);
}

/// 批量自动匹配：对标签页勾选的曲目逐首取候选并自动选最符合的一条。
/// 和单曲匹配一致，结果只进内存（tag_pending），点「保存」才写文件标签。
fn start_tag_batch_match(app: &AppWindow, state: &Rc<RefCell<AppState>>) {
    if app.get_tag_page_busy() {
        return;
    }
    let (ids, db, tx) = {
        let s = state.borrow();
        // 只跑用户勾选的曲目；一条都没勾就不默认跑全库
        let ids: Vec<i64> = s
            .selected
            .iter()
            .copied()
            .filter(|id| s.db.track(*id).is_some())
            .collect();
        (ids, s.db.clone(), s.meta_tx.clone())
    };
    let total = ids.len();
    if total == 0 {
        flash_status(app, "先在右侧勾选要批量匹配的曲目");
        app.set_tag_page_status("先勾选曲目再批量匹配".into());
        dlog("TAG_BATCH_MATCH_NO_SELECTION");
        return;
    }
    let source = app.get_tag_source();
    let exp_on = app.get_cfg_exp_source();
    if source == TAG_SOURCE_CN && !exp_on {
        app.set_tag_page_status("中文源已在设置里关闭：设置 → 在线歌词与封面源".into());
        return;
    }
    let cancel = Arc::new(AtomicBool::new(false));
    state.borrow_mut().tag_batch_cancel = Some(cancel.clone());
    app.set_tag_batch_running(true);
    app.set_tag_page_busy(true);
    app.set_tag_page_status(format!("批量匹配 0/{total}…").into());
    dlog(&format!(
        "TAG_BATCH_MATCH_START n={total} source={source} exp={exp_on}"
    ));
    // 逐首匹配每首要跑十几次网络请求，串行太慢；固定 4 个并发，够快又不至于打爆接口
    let workers = 4usize.min(total);
    let ids = Arc::new(ids);
    let next = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let done = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let ok_n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let fail_n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    std::thread::spawn(move || {
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let ids = ids.clone();
            let next = next.clone();
            let done = done.clone();
            let ok_n = ok_n.clone();
            let fail_n = fail_n.clone();
            let cancel = cancel.clone();
            let db = db.clone();
            let tx = tx.clone();
            handles.push(std::thread::spawn(move || loop {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= ids.len() {
                    break;
                }
                let id = ids[i];
                match db.track(id) {
                    Some(row) => match match_tag_row(&row, source, exp_on) {
                        Ok((id, p, _note)) => {
                            ok_n.fetch_add(1, Ordering::Relaxed);
                            let _ = tx.send(MetaEvent::TagBatchItem(Box::new((id, p))));
                        }
                        Err(_) => {
                            fail_n.fetch_add(1, Ordering::Relaxed);
                        }
                    },
                    None => {
                        fail_n.fetch_add(1, Ordering::Relaxed);
                    }
                }
                let d = done.fetch_add(1, Ordering::Relaxed) + 1;
                let _ = tx.send(MetaEvent::TagBatch {
                    done: d,
                    total,
                    ok: ok_n.load(Ordering::Relaxed),
                    fail: fail_n.load(Ordering::Relaxed),
                    finished: false,
                    stopped: false,
                });
            }));
        }
        for h in handles {
            let _ = h.join();
        }
        let _ = tx.send(MetaEvent::TagBatch {
            done: done.load(Ordering::Relaxed),
            total,
            ok: ok_n.load(Ordering::Relaxed),
            fail: fail_n.load(Ordering::Relaxed),
            finished: true,
            stopped: cancel.load(Ordering::Relaxed),
        });
    });
}

/// 保存兜底：只有这里会把内存里的匹配结果写进文件标签。
fn start_tag_save(app: &AppWindow, state: &Rc<RefCell<AppState>>) {
    if app.get_tag_page_busy() {
        return;
    }
    let (entries, db, backup, covers_dir, tx, cur, engine_on) = {
        let mut s = state.borrow_mut();
        if s.tag_pending.is_empty() {
            drop(s);
            app.set_tag_page_status("没有待保存的匹配结果".into());
            return;
        }
        let entries: Vec<(i64, PendingTag)> = s.tag_pending.drain().collect();
        (
            entries,
            s.db.clone(),
            s.db.setting("tag.backup").map(|v| v != "0").unwrap_or(true),
            s.covers.dir().to_path_buf(),
            s.meta_tx.clone(),
            s.current_id,
            s.engine.is_some(),
        )
    };
    // 正在播放的文件句柄被占着，写回不安全：留在待保存里，等暂停后再存
    let (entries, skipped): (Vec<_>, Vec<_>) = entries
        .into_iter()
        .partition(|(id, _)| !(engine_on && Some(*id) == cur));
    if !skipped.is_empty() {
        let mut s = state.borrow_mut();
        for (id, p) in skipped.iter() {
            s.tag_pending.insert(*id, p.clone());
        }
        let n = s.tag_pending.len();
        drop(s);
        app.set_tag_pending(n as i32);
    }
    if entries.is_empty() {
        app.set_tag_page_status("正在播放的曲目先暂停再保存".into());
        return;
    }
    let total = entries.len();
    // 封面只有勾了左栏的「覆盖」才会写回；标签与歌词照常保存
    let overwrite_cover = app.get_tag_cover_overwrite();
    app.set_tag_page_busy(true);
    app.set_tag_page_status(format!("正在保存 {total} 首…").into());
    dlog(&format!(
        "TAG_SAVE_START n={total} skipped={} backup={backup} cover_overwrite={overwrite_cover}",
        skipped.len()
    ));
    std::thread::spawn(move || {
        let mut ok = 0usize;
        let mut fail = 0usize;
        for (i, (id, p)) in entries.into_iter().enumerate() {
            let Some(row) = db.track(id) else {
                fail += 1;
                let _ = tx.send(MetaEvent::TagSave {
                    done: i + 1,
                    total,
                    ok,
                    fail,
                    note: "曲目已不在曲库".to_string(),
                    finished: false,
                });
                continue;
            };
            let path = PathBuf::from(&row.path);
            let mut err: Option<String> = None;
            let title = p.title.clone().unwrap_or_else(|| row.title.clone());
            let artist = p.artist.clone().unwrap_or_else(|| row.artist.clone());
            let album = p.album.clone().unwrap_or_else(|| row.album.clone());
            let year = p.year.unwrap_or(row.year);
            let track_no = p.track_no.unwrap_or(row.track_no);
            if p.title.is_some()
                || p.artist.is_some()
                || p.album.is_some()
                || p.year.is_some()
                || p.track_no.is_some()
            {
                if let Err(e) = tagwrite::write_fields(
                    &path,
                    backup,
                    &title,
                    &artist,
                    &album,
                    year,
                    track_no,
                ) {
                    err = Some(e);
                }
            }
            if err.is_none() && overwrite_cover {
                if let Some(bytes) = p.cover.as_deref() {
                    if let Err(e) = tagwrite::write_cover(&path, backup, Some(bytes)) {
                        err = Some(e);
                    }
                }
            }
            if err.is_none() {
                if let Some(text) = p.lyrics.as_deref() {
                    if let Err(e) = tagwrite::write_lyrics(&path, backup, Some(text), p.synced) {
                        err = Some(e);
                    }
                }
            }
            if let Some(e) = err {
                fail += 1;
                let _ = tx.send(MetaEvent::TagSave {
                    done: i + 1,
                    total,
                    ok,
                    fail,
                    note: e,
                    finished: false,
                });
                continue;
            }
            let (mt, sz) = file_stamp(&path);
            let mut cover_hash = None;
            let mut lyrics_db = None;
            if let Ok(m) = metadata::read_meta(&path) {
                if let Some(raw) = &m.cover {
                    let h = covers::fnv64(raw);
                    if covers::store_thumb(&covers_dir, h, raw) {
                        cover_hash = Some(h);
                    }
                }
                lyrics_db = m.lyrics.clone();
            }
            let _ = db.update_track_file(
                id,
                &title,
                &artist,
                &album,
                year,
                track_no,
                mt,
                sz,
                cover_hash,
                lyrics_db.as_deref(),
            );
            ok += 1;
            let _ = tx.send(MetaEvent::TagSave {
                done: i + 1,
                total,
                ok,
                fail,
                note: String::new(),
                finished: false,
            });
        }
        let _ = tx.send(MetaEvent::TagSave {
            done: total,
            total,
            ok,
            fail,
            note: String::new(),
            finished: true,
        });
    });
}

fn drain_meta(app: &AppWindow, state: &Rc<RefCell<AppState>>) {
    loop {
        let ev = {
            let s = state.borrow();
            s.meta_rx.try_recv()
        };
        match ev {
            Err(_) => break,
            Ok(ev) => handle_meta(app, state, ev),
        }
    }
}

fn handle_meta(app: &AppWindow, state: &Rc<RefCell<AppState>>, ev: MetaEvent) {
    match ev {
        MetaEvent::Editor(payload) => {
            app.set_tag_busy(false);
            match *payload {
                Ok((id, m)) => {
                    if state.borrow().editing != Some(id) {
                        return;
                    }
                    app.set_tag_lyrics(m.lyrics.clone().unwrap_or_default().into());
                    app.set_tag_has_lyrics(m.lyrics.as_deref().is_some_and(|s| !s.trim().is_empty()));
                    if let Some(raw) = &m.cover {
                        match image_from_bytes(raw, 320) {
                            Some(img) => {
                                app.set_tag_cover(img);
                                app.set_tag_has_cover(true);
                            }
                            None => {
                                app.set_tag_cover(slint::Image::default());
                                app.set_tag_has_cover(false);
                            }
                        }
                    }
                    app.set_tag_status("".into());
                }
                Err(e) => {
                    app.set_tag_status(e.clone().into());
                    dlog(&format!("TAG_OPEN_FAIL {e}"));
                }
            }
        }
        MetaEvent::TagDetail(payload) => match *payload {
            Ok((id, m)) => {
                if state.borrow().tag_detail_id != Some(id) {
                    return;
                }
                // 有匹配待写回时以内存里的匹配结果为准，别被磁盘上的旧歌词/封面盖掉
                let (pend_lyrics, pend_cover) = {
                    let s = state.borrow();
                    match s.tag_pending.get(&id) {
                        Some(p) => (p.lyrics.is_some(), p.cover.is_some()),
                        None => (false, false),
                    }
                };
                let has = m.lyrics.as_deref().is_some_and(|s| !s.trim().is_empty());
                if !pend_lyrics {
                    app.set_tag_d_lyrics(if has {
                        first_lyric_line(m.lyrics.as_deref().unwrap_or("")).into()
                    } else {
                        "".into()
                    });
                    app.set_tag_d_has_lyrics(has);
                }
                if !pend_cover {
                    if let Some(raw) = &m.cover {
                        match image_from_bytes(raw, 320) {
                            Some(img) => {
                                app.set_tag_d_cover(img);
                                app.set_tag_d_has_cover(true);
                            }
                            None => {
                                app.set_tag_d_cover(slint::Image::default());
                                app.set_tag_d_has_cover(false);
                            }
                        }
                    }
                }
                dlog(&format!(
                    "TAG_DETAIL id={id} lyrics={} cover={} pend_lyrics={pend_lyrics} pend_cover={pend_cover}",
                    has,
                    m.cover.is_some()
                ));
            }
            Err(e) => {
                app.set_tag_d_lyrics(format!("读取失败：{e}").into());
                app.set_tag_d_has_lyrics(false);
                dlog(&format!("TAG_DETAIL_FAIL {e}"));
            }
        },
        MetaEvent::Lrc(result) => match result {
            Ok(hits) => {
                let n = hits.len();
                let items: Vec<LrcPickItem> = hits
                    .iter()
                    .map(|h| LrcPickItem {
                        title: h.title.clone().into(),
                        artist: h.artist.clone().into(),
                        album: h.album.clone().into(),
                        duration: if h.duration > 0.0 {
                            fmt_time(h.duration).into()
                        } else {
                            "".into()
                        },
                        synced: h.synced.is_some(),
                    })
                    .collect();
                app.set_lrc_items(ModelRc::from(Rc::new(VecModel::from(items))));
                app.set_lrc_sel(-1);
                app.set_lrc_preview("".into());
                app.set_lrc_status(
                    if n == 0 {
                        "没有找到歌词，可改检索词再搜".to_string()
                    } else {
                        format!("共 {n} 条候选，选中后在右侧预览")
                    }
                    .into(),
                );
                state.borrow_mut().lrc_hits = hits;
                let top: Vec<String> = state
                    .borrow()
                    .lrc_hits
                    .iter()
                    .take(3)
                    .map(|h| format!("{}|{}|{:.0}s", h.title, h.artist, h.duration))
                    .collect();
                dlog(&format!("TAG_LRC_SEARCH ok={n} top={}", top.join(" ; ")));
            }
            Err(e) => {
                app.set_lrc_items(ModelRc::from(Rc::new(VecModel::<LrcPickItem>::default())));
                app.set_lrc_status(format!("LRCLIB · {}", human_net_error(&e)).into());
                dlog(&format!("TAG_LRC_SEARCH fail={e}"));
            }
        },
        MetaEvent::Caa(result) => match result {
            Ok(items) => {
                let n = items.len();
                let models: Vec<CoverPickItem> = items
                    .iter()
                    .map(|(hit, raw)| CoverPickItem {
                        label: hit.release.clone().into(),
                        img: image_from_bytes(raw, 160).unwrap_or_default(),
                    })
                    .collect();
                app.set_caa_items(ModelRc::from(Rc::new(VecModel::from(models))));
                app.set_caa_sel(-1);
                app.set_caa_status(
                    if n == 0 {
                        "没有找到封面，可改检索词再搜".to_string()
                    } else {
                        format!("共 {n} 张候选，选中后写回")
                    }
                    .into(),
                );
                state.borrow_mut().caa_hits = items;
                let top: Vec<String> = state
                    .borrow()
                    .caa_hits
                    .iter()
                    .take(3)
                    .map(|(h, _)| h.release.clone())
                    .collect();
                dlog(&format!("TAG_CAA_SEARCH ok={n} top={}", top.join(" ; ")));
            }
            Err(e) => {
                app.set_caa_items(ModelRc::from(Rc::new(VecModel::<CoverPickItem>::default())));
                app.set_caa_status(format!("封面 · {}", human_net_error(&e)).into());
                dlog(&format!("TAG_CAA_SEARCH fail={e}"));
            }
        },
        MetaEvent::Written(w) => {
            let w = *w;
            app.set_tag_busy(false);
            // 歌词编辑页本轮保存的收尾（成功即关页，失败留在页面上改）
            let lyr_target = state.borrow().lyr_edit_id == Some(w.id);
            let lyr_ok = w.result.is_ok();
            let lyr_note = w.note.clone();
            match w.result {
                Ok(()) => {
                    if let Some(m) = &w.meta {
                        let _ = state.borrow().db.update_track_file(
                            w.id,
                            &m.title,
                            &m.artist,
                            &m.album,
                            m.year,
                            m.track_no,
                            w.mtime,
                            w.size,
                            w.cover,
                            m.lyrics.as_deref(),
                        );
                        if m.cover.is_none() {
                            let _ = state.borrow().db.set_cover(w.id, None);
                        }
                    }
                    {
                        let mut guard = state.borrow_mut();
                        let s = &mut *guard;
                        invalidate_lists(s);
                    }
                    refresh_total(app, state);
                    if state.borrow().editing == Some(w.id) {
                        if let Some(m) = &w.meta {
                            app.set_tag_lyrics(m.lyrics.clone().unwrap_or_default().into());
                            app.set_tag_has_lyrics(
                                m.lyrics.as_deref().is_some_and(|s| !s.trim().is_empty()),
                            );
                            if let Some(raw) = &m.cover {
                                if let Some(img) = image_from_bytes(raw, 320) {
                                    app.set_tag_cover(img);
                                    app.set_tag_has_cover(true);
                                }
                            } else {
                                app.set_tag_cover(slint::Image::default());
                                app.set_tag_has_cover(false);
                            }
                        }
                    }
                    if state.borrow().current_id == Some(w.id) {
                        if let Some(m) = &w.meta {
                            app.set_now_title(m.title.clone().into());
                            app.set_now_artist(m.artist.clone().into());
                            app.set_now_album(m.album.clone().into());
                            let lyrics = m
                                .lyrics
                                .as_deref()
                                .map(metadata::parse_lyrics)
                                .unwrap_or_default();
                            let timed = lyrics.iter().any(|(t, _)| *t >= 0.0);
                            {
                                let mut guard = state.borrow_mut();
                                let s = &mut *guard;
                                s.cur_lyrics = lyrics.clone();
                                s.lyrics_model.clear();
                                for (t, text) in &lyrics {
                                    s.lyrics_model.push(LyricItem {
                                        text: text.clone().into(),
                                        time: *t as f32,
                                    });
                                }
                            }
                            app.set_lyric_index(-1);
                            app.set_lyric_note(
                                if lyrics.is_empty() || timed {
                                    ""
                                } else {
                                    "纯文本歌词 · 无时间轴，无法定位播放位置"
                                }
                                .into(),
                            );
                        }
                        if let Some(h) = w.cover {
                            state.borrow().covers.request(h, covers::HERO_PX);
                            let got = state.borrow().covers.get(h, covers::HERO_PX);
                            if let Some(buf) = got {
                                let (accent, deep) = accent_pair(&buf);
                                app.set_now_accent(accent);
                                app.set_now_accent_deep(deep);
                                let (bg_top, bg_bottom) = bg_pair(accent);
                                app.set_now_bg_top(bg_top);
                                app.set_now_bg_bottom(bg_bottom);
                                app.set_now_cover(slint::Image::from_rgba8(buf));
                                app.set_has_now_cover(true);
                            }
                        } else if w.meta.as_ref().is_some_and(|m| m.cover.is_none()) {
                            app.set_now_cover(slint::Image::default());
                            app.set_has_now_cover(false);
                        }
                    }
                    app.set_tag_status(w.note.clone().into());
                    app.set_lrc_status(w.note.clone().into());
                    flash_status(app, &w.note);
                    dlog(&format!("TAG_SAVE ok id={} note={}", w.id, w.note));
                }
                Err(e) => {
                    app.set_tag_status(e.clone().into());
                    app.set_lrc_status(e.clone().into());
                    dlog(&format!("TAG_SAVE_FAIL id={} err={e}", w.id));
                }
            }
            if lyr_target {
                app.set_lyr_busy(false);
                app.set_lyr_status(lyr_note.into());
                if lyr_ok {
                    app.set_lyr_open(false);
                    state.borrow_mut().lyr_edit_id = None;
                    // 标签页左栏的歌词首行跟着更新（数据库已在上面写过）
                    if state.borrow().tag_detail_id == Some(w.id) {
                        let lyr = state
                            .borrow()
                            .db
                            .track(w.id)
                            .and_then(|t| t.lyrics)
                            .unwrap_or_default();
                        app.set_tag_d_lyrics(first_lyric_line(&lyr).into());
                        app.set_tag_d_has_lyrics(!lyr.trim().is_empty());
                    }
                }
            }
        }
        MetaEvent::Batch { done, total, write, skip, cand, finished } => {
            let p = if total == 0 { 1.0 } else { done as f32 / total as f32 };
            app.set_batch_progress(p.min(1.0));
            app.set_batch_status(
                format!("已完成 {done}/{total} · 写入 {write} · 跳过 {skip} · 候选 {cand}").into(),
            );
            if finished {
                app.set_batch_running(false);
                state.borrow_mut().batch_cancel = None;
                {
                    let mut guard = state.borrow_mut();
                    let s = &mut *guard;
                    invalidate_lists(s);
                }
                refresh_total(app, state);
                let stopped = done < total;
                app.set_batch_status(
                    format!(
                        "{}：共 {total} 首 · 写入 {write} · 跳过 {skip} · 候选 {cand}",
                        if stopped { "已停止" } else { "完成" }
                    )
                    .into(),
                );
                dlog(&format!(
                    "TAG_BATCH_DONE total={total} write={write} skip={skip} cand={cand} stopped={stopped}"
                ));
            }
        }
        MetaEvent::TagCands(payload) => {
            app.set_tag_page_busy(false);
            match *payload {
                Ok((id, cands)) => {
                    let items: Vec<CandItem> = cands
                        .iter()
                        .map(|c| CandItem {
                            title: c.title.clone().into(),
                            artist: c.artist.clone().into(),
                            album: c.album.clone().into(),
                            duration: if c.duration > 0.0 {
                                fmt_time(c.duration).into()
                            } else {
                                "".into()
                            },
                            score: format!("{:.0}%", c.score * 100.0).into(),
                            score_value: c.score,
                            source: c.source.clone().into(),
                            cover: c
                                .cover
                                .as_deref()
                                .and_then(|raw| image_from_bytes(raw, 48))
                                .unwrap_or_default(),
                            has_cover: c.cover.is_some(),
                        })
                        .collect();
                    let n = items.len();
                    app.set_tag_cands(ModelRc::from(Rc::new(VecModel::from(items))));
                    app.set_tag_cand_sel(if n == 0 { -1 } else { 0 });
                    app.set_tag_cand_open(n > 0);
                    app.set_tag_page_status(
                        format!("{n} 条候选 · 选一条后点「确定」").into(),
                    );
                    let top: Vec<String> = cands
                        .iter()
                        .take(3)
                        .map(|c| {
                            format!(
                                "{}|{}|{}|{:.2}|{}",
                                c.source, c.title, c.artist, c.score, c.cover.is_some()
                            )
                        })
                        .collect();
                    {
                        let mut s = state.borrow_mut();
                        s.tag_cands = cands;
                        s.tag_cand_id = Some(id);
                    }
                    dlog(&format!("TAG_CANDS id={id} n={n} top={}", top.join(" ; ")));
                }
                Err(e) => {
                    app.set_tag_page_status(e.clone().into());
                    dlog(&format!("TAG_MATCH_FAIL err={e}"));
                }
            }
        }
        MetaEvent::LyricsEdit(payload) => {
            app.set_lyr_busy(false);
            match *payload {
                Ok(d) => {
                    let lines = split_lyric_lines(&d.text);
                    {
                        let mut s = state.borrow_mut();
                        s.lyr_edit_id = Some(d.id);
                        s.lyr_edit_mode = d.mode;
                        s.lyr_edit_synced = d.synced;
                        s.lyr_edit_lines = lines.clone();
                    }
                    app.set_lyr_title(d.title.clone().into());
                    app.set_lyr_file(d.path.clone().into());
                    app.set_lyr_mode(d.mode);
                    app.set_lyr_synced(d.synced);
                    push_lyr_lines(app, &lines);
                    let src = if d.mode == 0 { "内嵌歌词" } else { "同目录 .lrc" };
                    app.set_lyr_status(
                        if lines.is_empty() {
                            format!("{src}：还没有内容，直接输入即可")
                        } else {
                            format!(
                                "{src}：{} 行{}",
                                lines.len(),
                                if d.synced { " · 含时间轴" } else { "" }
                            )
                        }
                        .into(),
                    );
                    dlog(&format!(
                        "LYR_EDIT_LOAD id={} mode={} synced={} lines={}",
                        d.id,
                        d.mode,
                        d.synced,
                        lines.len()
                    ));
                }
                Err(e) => {
                    app.set_lyr_status(format!("读取歌词失败：{e}").into());
                    dlog(&format!("LYR_EDIT_LOAD_FAIL err={e}"));
                }
            }
        }
        MetaEvent::TagApplied(payload) => {
            app.set_tag_page_busy(false);
            let (id, p, note) = *payload;
            let n = {
                let mut s = state.borrow_mut();
                s.tag_pending.insert(id, p);
                s.tag_pending.len()
            };
            app.set_tag_pending(n as i32);
            app.set_tag_page_status(note.clone().into());
            dlog(&format!("TAG_APPLIED id={id} pending={n} note={note}"));
            if state.borrow().tag_detail_id == Some(id) {
                load_tag_detail(app, state, id);
            }
        }
        MetaEvent::TagBatchItem(payload) => {
            let (id, p) = *payload;
            let n = {
                let mut s = state.borrow_mut();
                s.tag_pending.insert(id, p);
                s.tag_pending.len()
            };
            app.set_tag_pending(n as i32);
            if state.borrow().tag_detail_id == Some(id) {
                load_tag_detail(app, state, id);
            }
        }
        MetaEvent::TagBatch { done, total, ok, fail, finished, stopped } => {
            if finished {
                state.borrow_mut().tag_batch_cancel = None;
                app.set_tag_batch_running(false);
                app.set_tag_page_busy(false);
                let msg = format!(
                    "{}：成功 {ok} · 未匹配 {fail}",
                    if stopped { "批量匹配已停止" } else { "批量匹配完成" }
                );
                app.set_tag_page_status(msg.into());
                dlog(&format!(
                    "TAG_BATCH_MATCH_DONE total={total} ok={ok} fail={fail} stopped={stopped}"
                ));
            } else {
                app.set_tag_page_status(
                    format!("批量匹配 {done}/{total} · 成功 {ok} · 未匹配 {fail}").into(),
                );
            }
        }
        MetaEvent::TagSave { done, total, ok, fail, note, finished } => {
            if finished {
                app.set_tag_page_busy(false);
                let left = state.borrow().tag_pending.len();
                app.set_tag_pending(left as i32);
                let msg = if fail == 0 {
                    format!("已保存 {ok} 首")
                } else {
                    format!("已保存 {ok} 首，失败 {fail} 首")
                };
                app.set_tag_page_status(msg.into());
                // 修改时间与封面可能变了：让标签页重新取窗口数据
                {
                    let mut s = state.borrow_mut();
                    s.list.start = usize::MAX;
                    s.list.rows.clear();
                    s.list.filled.clear();
                }
                dlog(&format!("TAG_SAVE_DONE ok={ok} fail={fail} total={total}"));
                // 写回后内嵌歌词/封面可能变了：刷新左栏
                let detail = state.borrow().tag_detail_id;
                if let Some(id) = detail {
                    load_tag_detail(app, state, id);
                }
            } else {
                let extra = if note.is_empty() { String::new() } else { format!("：{note}") };
                app.set_tag_page_status(format!("正在保存 {done}/{total}{extra}").into());
                dlog(&format!("TAG_SAVE_ITEM {done}/{total} ok={ok} fail={fail} {note}"));
            }
        }
    }
}

/// 当前详情页打开的歌单 id（非歌单返回 None）
fn detail_playlist(state: &Rc<RefCell<AppState>>) -> Option<i64> {
    match state.borrow().detail_sel.clone() {
        Some(Sel::Playlist(pid)) => Some(pid),
        _ => None,
    }
}

fn close_modal(app: &AppWindow, state: &Rc<RefCell<AppState>>) {
    state.borrow_mut().modal = 0;
    app.set_modal_open(false);
    app.set_modal_show_input(false);
    app.set_modal_is_picker(false);
    app.set_modal_danger(false);
    app.set_modal_input("".into());
    app.set_modal_items(ModelRc::new(VecModel::from(Vec::<PickItem>::new())));
}

/// 「清除数据」确认后：以相同参数重启本体（新进程启动时删除旧数据）
fn relaunch(app: &AppWindow) {
    if let Ok(exe) = std::env::current_exe() {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let mut cmd = std::process::Command::new(exe);
        cmd.args(args);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        match cmd.spawn() {
            Ok(_) => dlog("CLEAR_DATA relaunch ok"),
            Err(e) => dlog(&format!("CLEAR_DATA relaunch fail {e}")),
        }
    }
    let _ = app.hide();
    slint::quit_event_loop().ok();
}

/// 启动时若存在 clear.pending：等旧进程释放文件后删除应用自己生成的数据。
/// 只删 library.db / -wal / -shm、covers 缓存与托盘图标，绝不触碰用户音乐文件。
fn purge_after_clear(dir: &std::path::Path) {
    let marker = dir.join("clear.pending");
    if !marker.is_file() {
        return;
    }
    std::thread::sleep(std::time::Duration::from_millis(1200));
    let mut failed: Vec<&str> = Vec::new();
    for name in ["library.db", "library.db-wal", "library.db-shm", "tray.ico"] {
        let p = dir.join(name);
        for _ in 0..40 {
            if !p.exists() || std::fs::remove_file(&p).is_ok() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        if p.exists() {
            failed.push(name);
        }
    }
    let covers = dir.join("covers");
    if covers.is_dir() && std::fs::remove_dir_all(&covers).is_err() {
        failed.push("covers");
    }
    let _ = std::fs::remove_file(&marker);
    dlog(&format!(
        "CLEAR_DATA done dir={} failed={failed:?}",
        dir.display()
    ));
}

/// 文本输入弹窗（重命名 / 描述 / 新建歌单）
fn open_prompt(
    app: &AppWindow,
    state: &Rc<RefCell<AppState>>,
    kind: i32,
    title: &str,
    hint: &str,
    initial: &str,
    ok_label: &str,
    danger: bool,
) {
    state.borrow_mut().modal = kind;
    app.set_modal_title(title.into());
    app.set_modal_hint(hint.into());
    app.set_modal_input(initial.into());
    app.set_modal_show_input(true);
    app.set_modal_is_picker(false);
    app.set_modal_ok_label(ok_label.into());
    app.set_modal_danger(danger);
    app.set_modal_open(true);
}

/// 纯确认弹窗（清空歌单 / 删除歌单 / 清空最近播放）
fn open_confirm(
    app: &AppWindow,
    state: &Rc<RefCell<AppState>>,
    kind: i32,
    title: &str,
    hint: &str,
    ok_label: &str,
) {
    state.borrow_mut().modal = kind;
    app.set_modal_title(title.into());
    app.set_modal_hint(hint.into());
    app.set_modal_input("".into());
    app.set_modal_show_input(false);
    app.set_modal_is_picker(false);
    app.set_modal_ok_label(ok_label.into());
    app.set_modal_danger(true);
    app.set_modal_open(true);
}

/// 选择目标歌单；还没有歌单时直接走「新建并加入」
fn open_picker(app: &AppWindow, state: &Rc<RefCell<AppState>>, track_id: i64) {
    let (items, ids) = {
        let s = state.borrow();
        let ps = s.db.playlists();
        let items: Vec<PickItem> = ps
            .iter()
            .map(|p| PickItem {
                name: p.name.clone().into(),
                sub: format!("{} 首", p.count).into(),
            })
            .collect();
        (items, ps.iter().map(|p| p.id).collect::<Vec<i64>>())
    };
    if items.is_empty() {
        open_prompt(
            app,
            state,
            4,
            "新建歌单",
            "还没有歌单，起个名字，创建后这首歌会加进去",
            "",
            "创建并加入",
            false,
        );
        state.borrow_mut().picker_track = Some(track_id);
        return;
    }
    {
        let mut s = state.borrow_mut();
        s.modal = 1;
        s.picker_track = Some(track_id);
        s.picker_ids = ids;
    }
    app.set_modal_title("加入歌单".into());
    app.set_modal_hint("选择目标歌单".into());
    app.set_modal_show_input(false);
    app.set_modal_is_picker(true);
    app.set_modal_danger(false);
    app.set_modal_items(ModelRc::new(VecModel::from(items)));
    app.set_modal_open(true);
}

/// 按当前歌单重新灌详情页数据（改名/描述/增删/排序后调用）
fn reload_playlist_detail(app: &AppWindow, state: &Rc<RefCell<AppState>>) {
    let Some(pid) = detail_playlist(state) else {
        return;
    };
    let (name, sub, cover, total);
    {
        let mut guard = state.borrow_mut();
        let s = &mut *guard;
        name = s
            .db
            .playlists()
            .into_iter()
            .find(|p| p.id == pid)
            .map(|p| p.name)
            .unwrap_or_else(|| "歌单".to_string());
        let tracks = s.db.playlist_tracks_sorted(pid, s.sorts[7], s.sort_desc[7]);
        let desc = s.db.playlist_desc(pid);
        let rows: Vec<RowData> = tracks.into_iter().map(|t| track_to_row(t, &s.fav)).collect();
        cover = rows.iter().find_map(|r| r.cover);
        let ids: Vec<i64> = rows
            .iter()
            .filter_map(|r| match r.sel {
                Sel::Track(id) => Some(id),
                _ => None,
            })
            .collect();
        total = rows.len();
        sub = if desc.is_empty() {
            format!("歌单 · {total} 首")
        } else {
            format!("歌单 · {total} 首 · {desc}")
        };
        s.detail.reset(0, total, ids, rows);
        s.detail.from_cache = true;
        s.detail.sort = s.sorts[7];
        s.detail.desc = s.sort_desc[7];
        s.detail_cover = cover;
    }
    app.set_detail_title(name.into());
    app.set_detail_sub(sub.into());
    app.set_detail_total(total as i32);
    app.set_detail_is_playlist(true);
    app.set_detail_has_cover(cover.is_some());
    if let Some(h) = cover {
        match state.borrow().covers.get(h, covers::HERO_PX) {
            Some(buf) => app.set_detail_cover(slint::Image::from_rgba8(buf)),
            None => state.borrow().covers.request(h, covers::HERO_PX),
        }
    }
    sync_detail(app, state);
    if app.get_route() == 3 {
        enter_route(app, state, 3);
    }
}

/// 歌单内上移 / 下移
fn move_detail_item(app: &AppWindow, state: &Rc<RefCell<AppState>>, abs: usize, up: bool) {
    let Some(pid) = detail_playlist(state) else {
        return;
    };
    let Some(RowData { sel: Sel::Track(id), .. }) = row_at_detail(state, abs) else {
        return;
    };
    let moved = state.borrow().db.move_item(pid, id, up);
    if moved {
        let scroll = app.get_scroll_detail();
        reload_playlist_detail(app, state);
        // 排序后内容整体位移，保持滚动位置不跳
        app.set_scroll_detail(scroll);
        dlog(&format!("PLAYLIST_MOVE id={id} up={up}"));
    }
}

/// 歌单内移除单曲
fn remove_detail_item(app: &AppWindow, state: &Rc<RefCell<AppState>>, abs: usize) {
    let Some(pid) = detail_playlist(state) else {
        return;
    };
    let Some(RowData { sel: Sel::Track(id), .. }) = row_at_detail(state, abs) else {
        return;
    };
    state.borrow().db.remove_from_playlist(pid, id);
    reload_playlist_detail(app, state);
    flash_status(app, "已从歌单移除");
    dlog(&format!("PLAYLIST_REMOVE id={id} playlist={pid}"));
}

/// 刷新两个窗口里与当前曲目相关的高亮
fn refresh_highlight(state: &Rc<RefCell<AppState>>) {
    let mut guard = state.borrow_mut();
    let s = &mut *guard;
    let cur = s.current_id;
    refresh_highlight_view(&mut s.list, cur);
    refresh_highlight_view(&mut s.detail, cur);
}

fn refresh_highlight_view(view: &mut ListView, cur: Option<i64>) {
    for i in 0..view.rows.len().min(view.model.row_count()) {
        let want = matches!(view.rows[i].sel, Sel::Track(id) if Some(id) == cur);
        if let Some(mut it) = view.model.row_data(i) {
            if it.is_current != want {
                it.is_current = want;
                view.model.set_row_data(i, it);
            }
        }
    }
}

/// 列表封面解码完成：只贴到仍然驻留该封面的行
fn set_cover_in_view(view: &mut ListView, hash: u64, buf: &slint::SharedPixelBuffer<slint::Rgba8Pixel>) {
    for i in 0..view.rows.len().min(view.model.row_count()) {
        if view.rows[i].cover == Some(hash) {
            if let Some(mut it) = view.model.row_data(i) {
                it.cover = slint::Image::from_rgba8(buf.clone());
                it.has_cover = true;
                view.model.set_row_data(i, it);
            }
        }
    }
}

fn drain_covers(app: &AppWindow, state: &Rc<RefCell<AppState>>) {
    let t0 = std::time::Instant::now();
    let loaded = {
        let s = state.borrow();
        s.covers.poll()
    };
    let mut guard = state.borrow_mut();
    let s = &mut *guard;
    // 上一轮积压 + 本轮新解码，合并后按限额提交：每 tick 最多 4 张列表封面，
    // 避免快滚时同一帧里批量上传纹理（纹理提交是快滚 commit 冲高的直接来源之一）。
    let mut queue: std::collections::VecDeque<((u64, u32), SharedPixelBuffer<Rgba8Pixel>)> =
        std::mem::take(&mut s.cover_backlog);
    queue.extend(loaded);
    if queue.is_empty() {
        return;
    }
    let n = queue.len();
    let mut budget = 4usize;
    while let Some(((hash, size), buf)) = queue.pop_front() {
        if size == covers::LIST_PX {
            if budget == 0 {
                queue.push_front(((hash, size), buf));
                break;
            }
            budget -= 1;
            set_cover_in_view(&mut s.list, hash, &buf);
            set_cover_in_view(&mut s.detail, hash, &buf);
        } else if size == covers::HERO_PX {
            if s.cur_cover == Some(hash) {
                let (accent, deep) = accent_pair(&buf);
                dlog(&format!(
                    "ACCENT id={} accent=#{:02x}{:02x}{:02x} deep=#{:02x}{:02x}{:02x}",
                    s.current_id.unwrap_or(-1),
                    accent.red(),
                    accent.green(),
                    accent.blue(),
                    deep.red(),
                    deep.green(),
                    deep.blue()
                ));
                app.set_now_accent(accent);
                app.set_now_accent_deep(deep);
                let (bg_top, bg_bottom) = bg_pair(accent);
                app.set_now_bg_top(bg_top);
                app.set_now_bg_bottom(bg_bottom);
                app.set_now_cover(slint::Image::from_rgba8(buf.clone()));
                app.set_has_now_cover(true);
            }
            if s.detail_cover == Some(hash) {
                app.set_detail_cover(slint::Image::from_rgba8(buf.clone()));
                app.set_detail_has_cover(true);
            }
        }
    }
    let backlog = queue.len();
    s.cover_backlog = queue;
    let ms = t0.elapsed().as_secs_f32() * 1000.0;
    if ms > 5.0 {
        dlog(&format!("COVERS_SLOW n={n} applied={} backlog={backlog} total={ms:.1}ms", 4usize.saturating_sub(budget)));
    }
}

/// 结束当前这次播放记录：回填累计时长；`completed` 表示播到了结尾。
/// 完全没听到（不足 1 秒且未播完）视为误点，直接删掉该行，不污染统计。
fn finish_play_log(s: &mut AppState, completed: bool) {
    if let Some(id) = s.play_log_id.take() {
        let ms = s.play_accum_ms;
        if !completed && ms < 1000 {
            s.db.drop_play(id);
        } else {
            s.db.update_play(id, ms, completed);
        }
    }
    s.play_accum_ms = 0;
    s.play_flushed_ms = 0;
}

/// 每 tick 累计实际收听时长：只在真正出声（未暂停）时按时钟累加，
/// 拖动进度条不会虚增；每满 5 秒或暂停时落盘一次，异常退出最多丢 5 秒。
fn account_play_time(state: &Rc<RefCell<AppState>>) {
    let flush = {
        let mut s = state.borrow_mut();
        let Some(id) = s.play_log_id else {
            return;
        };
        let playing =
            s.current_id.is_some() && s.engine.as_ref().is_some_and(|e| !e.is_paused());
        let now = Instant::now();
        // 上限 1 秒：系统挂起后恢复不会把休眠时间算成收听
        let dt = (now - s.play_tick_at).as_secs_f64().min(1.0);
        s.play_tick_at = now;
        if playing {
            s.play_accum_ms += (dt * 1000.0) as i64;
        }
        let delta = s.play_accum_ms - s.play_flushed_ms;
        if delta >= 5000 || (!playing && delta >= 1000) {
            s.play_flushed_ms = s.play_accum_ms;
            Some((id, s.play_accum_ms))
        } else {
            None
        }
    };
    if let Some((id, ms)) = flush {
        state.borrow().db.update_play(id, ms, false);
    }
}

fn drain_audio(app: &AppWindow, state: &Rc<RefCell<AppState>>) {
    loop {
        let ev = {
            let s = state.borrow();
            s.audio_rx.try_recv()
        };
        match ev {
            Ok(AudioEvent::Ended) => {
                // 真实播到结尾：认定完整播放，并把累计时长落盘
                {
                    let mut s = state.borrow_mut();
                    finish_play_log(&mut s, true);
                }
                let next = {
                    let mut s = state.borrow_mut();
                    if s.queue.len() == 0 {
                        None
                    } else {
                        s.queue.next(true)
                    }
                };
                dlog(&format!("TRACK_ENDED next={next:?}"));
                match next {
                    Some(id) => play_track(app, state, id, 0.0, true),
                    None => {
                        app.set_is_playing(false);
                        flash_status(app, "播放结束");
                    }
                }
            }
            Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
        }
    }
}

/// 立即把黑胶角度落盘（暂停 / 离开播放页 / 退出时调用）
fn save_vinyl(state: &Rc<RefCell<AppState>>) {
    let mut s = state.borrow_mut();
    if !s.vinyl_dirty {
        return;
    }
    let a = s.vinyl_angle;
    s.db.set_setting("vinyl.angle", &format!("{a:.1}"));
    s.vinyl_dirty = false;
    dlog(&format!("VINYL_SAVE {a:.1}"));
}

/// 每 5s 把当前曲目与进度写回 settings（退出后恢复用）
fn save_session_periodic(app: &AppWindow, state: &Rc<RefCell<AppState>>) {
    let mut s = state.borrow_mut();
    if s.session_at.elapsed() < Duration::from_secs(5) {
        return;
    }
    s.session_at = Instant::now();
    let Some(id) = s.current_id else { return };
    let pos = s.engine.as_ref().map(|e| e.position_secs()).unwrap_or(0.0);
    s.db.set_setting("session.track", &id.to_string());
    s.db.set_setting("session.pos", &format!("{pos:.2}"));
    s.db.set_setting("session.volume", &format!("{:.3}", app.get_volume()));
}

/// 覆盖式切页：先让遮罩变浓（110ms），全遮住时切换路由，再淡出（250ms）
fn nav_to(app: &AppWindow, state: &Rc<RefCell<AppState>>, route: i32) {
    let mut s = state.borrow_mut();
    if s.nav_phase == 0 && app.get_route() == route {
        return;
    }
    // 换页时清掉上一页的行选中，避免高亮错落到新页面的同下标行上
    app.set_list_sel(-1);
    app.set_detail_sel(-1);
    s.nav_pending = Some(route);
    if s.nav_phase == 0 {
        s.nav_phase = 1;
        s.nav_last = Instant::now();
        s.nav_t0 = s.nav_last;
        s.nav_steps = 0;
    }
}

fn update_position(app: &AppWindow, state: &Rc<RefCell<AppState>>) {
    let Some(engine) = state.borrow().engine.clone() else { return };
    let (dur, pos, lyrics) = {
        let mut s = state.borrow_mut();
        if s.current_id.is_none() {
            return;
        }
        let dur = s.cur_duration;
        let mut pos = engine.position_secs().min(dur.max(0.0));
        // 刚点过进度条：引擎位置可能还停在旧值，先按目标位置显示，400ms 后交还
        if let Some((r, t0)) = s.seek_hold {
            if t0.elapsed() < Duration::from_millis(400) {
                pos = (r as f64) * dur;
            } else {
                s.seek_hold = None;
            }
        }
        (dur, pos, s.cur_lyrics.clone())
    };
    if dur > 0.0 {
        app.set_position((pos / dur) as f32);
    }
    app.set_position_text(fmt_time(pos).into());
    app.set_is_playing(!engine.is_paused());

    if !lyrics.is_empty() {
        let mut active = -1i32;
        for (i, (t, _)) in lyrics.iter().enumerate() {
            // 纯文本歌词时间为 -1，不参与高亮
            if *t >= 0.0 && *t <= pos + 0.15 {
                active = i as i32;
            } else if *t > pos + 0.15 {
                break;
            }
        }
        if active != app.get_lyric_index() {
            dlog(&format!("LYRIC_LINE {active} pos={pos:.1}"));
            app.set_lyric_index(active);
        }
    }
}

/// 播放页歌词：用户手动滚动后连续 2 秒没有新滚动就解除锁定。
/// 解锁只是恢复「允许跟随」，不会立即回中——回中发生在下一次换行（Slint 侧补间）。
/// 暂停或离开播放页时倒计时冻结，恢复播放后重新计满 2 秒。
fn tick_lyric_follow(app: &AppWindow, state: &Rc<RefCell<AppState>>) {
    if !app.get_lyric_free() {
        return;
    }
    let playing = app.get_is_playing() && app.get_route() == 6;
    let mut s = state.borrow_mut();
    if !playing {
        s.lyric_free_at = Some(Instant::now());
        return;
    }
    let expired = s
        .lyric_free_at
        .map(|t| t.elapsed() >= Duration::from_secs(2))
        .unwrap_or(true);
    if expired {
        s.lyric_free_at = None;
        drop(s);
        app.set_lyric_free(false);
        dlog("LYRIC_FOLLOW_ON");
    }
}

fn play_abs(app: &AppWindow, state: &Rc<RefCell<AppState>>, abs: usize) {
    let id = {
        let s = state.borrow();
        s.queue.ids.get(abs).copied()
    };
    if let Some(id) = id {
        play_track(app, state, id, 0.0, true);
    }
}

/// 刷新播放队列浮层：按实际播放顺序（随机时即打乱后的顺序）取标题/艺人/时长
fn refresh_queue(app: &AppWindow, state: &Rc<RefCell<AppState>>) {
    let (ids, pos) = {
        let s = state.borrow();
        (s.queue.order_ids(), s.queue.current_pos())
    };
    let db = state.borrow().db.clone();
    let mut items: Vec<QueueItem> = Vec::with_capacity(ids.len());
    for (i, id) in ids.iter().enumerate() {
        if let Some(t) = db.track(*id) {
            items.push(QueueItem {
                title: t.title.as_str().into(),
                artist: t.artist.as_str().into(),
                dur: fmt_time(t.duration).into(),
                active: i == pos,
            });
        }
    }
    app.set_queue_items(ModelRc::new(VecModel::from(items)));
}

/// 按 id 播放：直接从库里取这一行，队列只决定“下一首/上一首”的顺序
fn play_track(app: &AppWindow, state: &Rc<RefCell<AppState>>, id: i64, start: f64, autoplay: bool) {
    let Some(row) = state.borrow().db.track(id) else {
        dlog(&format!("PLAY_MISSING id={id}"));
        return;
    };
    let abs = {
        let mut s = state.borrow_mut();
        s.queue.jump_to_id(id);
        s.queue.ids.iter().position(|&x| x == id).unwrap_or(0)
    };
    play_row_with(app, state, row, abs, start, autoplay);
}

fn play_row_with(
    app: &AppWindow,
    state: &Rc<RefCell<AppState>>,
    row: db::TrackRow,
    abs: usize,
    start: f64,
    autoplay: bool,
) {
    let mut s = state.borrow_mut();
    let Some(engine) = s.engine.clone() else {
        drop(s);
        flash_status(app, "音频设备不可用");
        return;
    };
    s.queue.jump_to_id(row.id);
    let raw_lyrics = match row.lyrics.as_deref() {
        Some(t) if !t.trim().is_empty() => Some(t.to_string()),
        _ => metadata::read_sidecar_lyrics(std::path::Path::new(&row.path)),
    };
    let lyrics = raw_lyrics
        .as_deref()
        .map(metadata::parse_lyrics)
        .unwrap_or_default();
    let lyrics_timed = lyrics.iter().any(|(t, _)| *t >= 0.0);

    s.current_id = Some(row.id);
    s.current_idx = Some(abs);
    s.cur_duration = row.duration;
    s.cur_lyrics = lyrics.clone();
    s.cur_cover = row.cover;

    s.lyrics_model.clear();
    for (t, text) in &lyrics {
        s.lyrics_model.push(LyricItem {
            text: text.clone().into(),
            time: *t as f32,
        });
    }
    // 结算上一首的收听时长（切歌不算播完），再开始记录这一首
    finish_play_log(&mut s, false);
    s.play_log_id = Some(s.db.record_play(row.id, 0));
    s.play_accum_ms = 0;
    s.play_flushed_ms = 0;
    s.play_tick_at = Instant::now();
    s.db.set_setting("session.track", &row.id.to_string());
    s.db.set_setting("session.pos", &format!("{start:.2}"));

    drop(s);

    dlog(&format!("UI_PLAY id={} idx={abs} title={}", row.id, row.title));
    app.set_now_title(row.title.clone().into());
    app.set_now_artist(row.artist.clone().into());
    app.set_now_album(row.album.clone().into());
    app.set_duration_text(fmt_time(row.duration).into());
    app.set_duration_secs(row.duration as f32);
    app.set_position(start as f32);
    app.set_position_text(fmt_time(start).into());
    app.set_lyric_index(-1);
    app.set_lyric_note(
        if lyrics.is_empty() {
            ""
        } else if lyrics_timed {
            ""
        } else {
            "纯文本歌词 · 无时间轴，无法定位播放位置"
        }
        .into(),
    );
    app.set_now_origin(state.borrow().now_origin);
    dlog(&format!(
        "UI_LYRICS id={} lines={} timed={}",
        row.id,
        lyrics.len(),
        lyrics_timed
    ));

    match row.cover {
        Some(h) => {
            let got = state.borrow().covers.get(h, covers::HERO_PX);
            match got {
                Some(buf) => {
                    let (accent, deep) = accent_pair(&buf);
                    dlog(&format!(
                        "ACCENT id={} accent=#{:02x}{:02x}{:02x} deep=#{:02x}{:02x}{:02x}",
                        row.id,
                        accent.red(),
                        accent.green(),
                        accent.blue(),
                        deep.red(),
                        deep.green(),
                        deep.blue()
                    ));
                    app.set_now_accent(accent);
                    app.set_now_accent_deep(deep);
                    let (bg_top, bg_bottom) = bg_pair(accent);
                    app.set_now_bg_top(bg_top);
                    app.set_now_bg_bottom(bg_bottom);
                    app.set_now_cover(slint::Image::from_rgba8(buf));
                    app.set_has_now_cover(true);
                }
                None => {
                    app.set_now_cover(slint::Image::default());
                    app.set_has_now_cover(false);
                    state.borrow().covers.request(h, covers::HERO_PX);
                }
            }
        }
        None => {
            app.set_now_cover(slint::Image::default());
            app.set_has_now_cover(false);
        }
    }

    // 刷新列表中"正在播放"的高亮
    refresh_highlight(state);
    let is_fav = state.borrow().fav.contains(&row.id);
    app.set_is_fav(is_fav);

    engine.load_with(std::path::Path::new(&row.path), start, autoplay);
    app.set_is_playing(autoplay);
}
