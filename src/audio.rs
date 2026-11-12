//! 真实音频输出链路：cpal(WASAPI) + symphonia 解码 + 环形缓冲 + 高质量重采样。
//!
//! 线程模型：
//! - 音频回调线程：只做环形缓冲搬运、音量平滑、声道映射，不做磁盘/解码工作。
//! - 解码线程：symphonia 解包解码 -> 可选的 sinc 重采样 -> 推入环形缓冲。
//! - 主线程：只发命令、读计数器，绝不做磁盘/解码工作。

use crate::resample::SincResampler;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample, StreamConfig};
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{DecoderOptions, CODEC_TYPE_NULL};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::{Time, TimeBase};

const RING_SECONDS: f64 = 0.35;

pub struct Shared {
    playing: AtomicBool,
    paused: AtomicBool,
    volume_bits: AtomicU32,
    flush_gen: AtomicU32,
    flush_done: AtomicU32,
    fade_out: AtomicBool,
    frames_played: AtomicU64,
    seek_base_ms: AtomicU64,
    out_rate: AtomicU32,
    out_channels: AtomicU32,
    pub underruns: AtomicU64,
    pub ready: AtomicBool,
}

impl Shared {
    fn new() -> Self {
        Self {
            playing: AtomicBool::new(false),
            paused: AtomicBool::new(true),
            volume_bits: AtomicU32::new(0.85f32.to_bits()),
            flush_gen: AtomicU32::new(0),
            flush_done: AtomicU32::new(0),
            fade_out: AtomicBool::new(false),
            frames_played: AtomicU64::new(0),
            seek_base_ms: AtomicU64::new(0),
            out_rate: AtomicU32::new(48000),
            out_channels: AtomicU32::new(2),
            underruns: AtomicU64::new(0),
            ready: AtomicBool::new(false),
        }
    }
}

pub struct Engine {
    shared: Arc<Shared>,
    tx: Sender<Cmd>,
}

impl Clone for Engine {
    fn clone(&self) -> Self {
        Self {
            shared: self.shared.clone(),
            tx: self.tx.clone(),
        }
    }
}

enum Cmd {
    Load {
        path: PathBuf,
        start: f64,
        autoplay: bool,
        req_ms: f64,
    },
    Seek(f64),
    Stop,
}

impl Engine {
    pub fn start(on_end: Arc<dyn Fn() + Send + Sync>) -> Result<Self, String> {
        let shared = Arc::new(Shared::new());
        let (tx, rx) = std::sync::mpsc::channel::<Cmd>();

        // ---- 音频设备线程 ----
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
        let rb = HeapRb::<f32>::new((48000.0 * RING_SECONDS) as usize * 2);
        let (prod, cons) = rb.split();
        let sh = shared.clone();
        std::thread::Builder::new()
            .name("audio-out".into())
            .spawn(move || {
                let host = cpal::default_host();
                let device = match host.default_output_device() {
                    Some(d) => d,
                    None => {
                        let _ = ready_tx.send(Err("没有可用的音频输出设备".into()));
                        return;
                    }
                };
                let supported = match device.default_output_config() {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = ready_tx.send(Err(format!("读取设备格式失败: {e}")));
                        return;
                    }
                };
                let sample_format = supported.sample_format();
                let config: StreamConfig = supported.config();
                sh.out_rate.store(config.sample_rate.0, Ordering::Relaxed);
                sh.out_channels
                    .store(config.channels as u32, Ordering::Relaxed);
                let rate = config.sample_rate.0;
                let channels = config.channels as usize;
                crate::dlog(&format!(
                    "AUDIO_DEVICE format={sample_format:?} rate={rate} channels={channels}"
                ));

                let r = match sample_format {
                    SampleFormat::F32 => build_stream::<f32>(&device, &config, sh.clone(), cons),
                    SampleFormat::I16 => build_stream::<i16>(&device, &config, sh.clone(), cons),
                    SampleFormat::U16 => build_stream::<u16>(&device, &config, sh.clone(), cons),
                    SampleFormat::I32 => build_stream::<i32>(&device, &config, sh.clone(), cons),
                    other => Err(format!("不支持的设备采样格式: {other:?}")),
                };
                let stream = match r {
                    Ok(s) => s,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                if let Err(e) = stream.play() {
                    let _ = ready_tx.send(Err(format!("启动音频流失败: {e}")));
                    return;
                }
                sh.ready.store(true, Ordering::Release);
                let _ = ready_tx.send(Ok(()));
                // 保活：cpal Stream 必须在本线程内持续存活
                loop {
                    std::thread::sleep(Duration::from_secs(3600));
                }
            })
            .map_err(|e| e.to_string())?;

        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err("音频设备初始化超时".into()),
        }

        // ---- 解码线程 ----
        let sh = shared.clone();
        std::thread::Builder::new()
            .name("decoder".into())
            .spawn(move || decoder_loop(prod, sh, rx, on_end))
            .map_err(|e| e.to_string())?;

        Ok(Self { shared, tx })
    }

    pub fn load(&self, path: &Path, start_secs: f64) {
        self.load_with(path, start_secs, true);
    }

    /// autoplay=false 时只装载并定位，保持静音（用于启动恢复上次进度）
    pub fn load_with(&self, path: &Path, start_secs: f64, autoplay: bool) {
        self.shared.paused.store(!autoplay, Ordering::Relaxed);
        self.shared.playing.store(true, Ordering::Relaxed);
        let _ = self.tx.send(Cmd::Load {
            path: path.to_path_buf(),
            start: start_secs,
            autoplay,
            req_ms: crate::now_ms(),
        });
    }

    pub fn frames(&self) -> u64 {
        self.shared.frames_played.load(Ordering::Relaxed)
    }

    pub fn set_paused(&self, paused: bool) {
        self.shared.paused.store(paused, Ordering::Relaxed);
    }

    pub fn is_paused(&self) -> bool {
        self.shared.paused.load(Ordering::Relaxed)
    }

    pub fn seek(&self, secs: f64) {
        let _ = self.tx.send(Cmd::Seek(secs));
    }

    pub fn set_volume(&self, v: f32) {
        self.shared
            .volume_bits
            .store(v.clamp(0.0, 1.5).to_bits(), Ordering::Relaxed);
    }

    pub fn position_secs(&self) -> f64 {
        let base = self.shared.seek_base_ms.load(Ordering::Relaxed) as f64 / 1000.0;
        let rate = self.shared.out_rate.load(Ordering::Relaxed) as f64;
        base + self.shared.frames_played.load(Ordering::Relaxed) as f64 / rate
    }

    pub fn out_rate(&self) -> u32 {
        self.shared.out_rate.load(Ordering::Relaxed)
    }

    pub fn underruns(&self) -> u64 {
        self.shared.underruns.load(Ordering::Relaxed)
    }
}

fn build_stream<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    shared: Arc<Shared>,
    mut cons: HeapCons<f32>,
) -> Result<cpal::Stream, String>
where
    T: SizedSample + FromSample<f32>,
{
    let device_channels = config.channels as usize;
    let mut scratch: Vec<f32> = Vec::new();
    let mut last_flush = shared.flush_gen.load(Ordering::Relaxed);
    let mut cur_vol: f32 = 0.0;
    // 切歌/暂停用的 100ms 增益斜坡，避免爆音
    let mut gain: f32 = 0.0;
    let rate = config.sample_rate.0 as f32;
    let gain_step = 1.0 / (0.10 * rate);

    let err_fn = |e| crate::dlog(&format!("AUDIO_STREAM_ERROR {e}"));

    device
        .build_output_stream(
            config,
            move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
                let gen = shared.flush_gen.load(Ordering::Relaxed);
                if gen != last_flush {
                    cons.clear();
                    last_flush = gen;
                    // 清空后从 0 增益重新淡入，避免新曲目在满增益下突然起播造成爆音
                    gain = 0.0;
                    shared.fade_out.store(false, Ordering::Relaxed);
                    shared.flush_done.store(gen, Ordering::Release);
                }
                let paused = shared.paused.load(Ordering::Relaxed)
                    || !shared.playing.load(Ordering::Relaxed);
                let fading = shared.fade_out.load(Ordering::Relaxed);
                let target = if paused || fading { 0.0 } else { 1.0 };
                if paused && gain <= 0.0005 {
                    gain = 0.0;
                    for s in data.iter_mut() {
                        *s = T::from_sample(0.0f32);
                    }
                    return;
                }

                scratch.resize(data.len(), 0.0);
                let got = cons.pop_slice(&mut scratch);
                if got < data.len() {
                    shared.underruns.fetch_add(1, Ordering::Relaxed);
                    for s in scratch[got..].iter_mut() {
                        *s = 0.0;
                    }
                }
                let frames = got / 2;
                shared
                    .frames_played
                    .fetch_add(frames as u64, Ordering::Relaxed);

                let vol_target = f32::from_bits(shared.volume_bits.load(Ordering::Relaxed));
                let n = data.len() / device_channels;
                for f in 0..n {
                    let l = scratch.get(f * 2).copied().unwrap_or(0.0);
                    let r = scratch.get(f * 2 + 1).copied().unwrap_or(0.0);
                    cur_vol += (vol_target - cur_vol) * 0.0008;
                    gain += (target - gain).clamp(-gain_step, gain_step);
                    let g = cur_vol * gain;
                    let (l, r) = (l * g, r * g);
                    let base = f * device_channels;
                    match device_channels {
                        1 => data[base] = T::from_sample((l + r) * 0.5),
                        2 => {
                            data[base] = T::from_sample(l);
                            data[base + 1] = T::from_sample(r);
                        }
                        _ => {
                            data[base] = T::from_sample(l);
                            data[base + 1] = T::from_sample(r);
                            for slot in data[base + 2..base + device_channels].iter_mut() {
                                *slot = T::from_sample(0.0f32);
                            }
                        }
                    }
                }
            },
            err_fn,
            None,
        )
        .map_err(|e| format!("构建输出流失败: {e}"))
}

struct Playback {
    reader: Box<dyn FormatReader>,
    decoder: Box<dyn symphonia::core::codecs::Decoder>,
    track_id: u32,
    src_rate: u32,
    src_channels: usize,
    resampler: Option<SincResampler>,
    eof: bool,
}

impl Playback {
    fn open(
        path: &Path,
        start_secs: f64,
        out_rate: u32,
        out_channels: usize,
    ) -> Result<Self, String> {
        let file = std::fs::File::open(path).map_err(|e| format!("打开文件失败: {e}"))?;
        let mss = MediaSourceStream::new(Box::new(file), Default::default());

        let mut hint = Hint::new();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(ext);
        }
        let probed = symphonia::default::get_probe()
            .format(
                &hint,
                mss,
                &FormatOptions::default(),
                &MetadataOptions::default(),
            )
            .map_err(|e| format!("探测容器失败: {e}"))?;
        let mut reader = probed.format;

        let track = reader
            .default_track()
            .or_else(|| reader.tracks().first())
            .ok_or_else(|| "没有音频轨道".to_string())?;
        let track_id = track.id;
        let params = track.codec_params.clone();
        if params.codec == CODEC_TYPE_NULL {
            return Err("不支持的编码".into());
        }
        let src_rate = params.sample_rate.unwrap_or(out_rate);
        let src_channels = params.channels.map(|c| c.count()).unwrap_or(out_channels).max(1);
        let decoder = symphonia::default::get_codecs()
            .make(&params, &DecoderOptions::default())
            .map_err(|e| format!("创建解码器失败: {e}"))?;

        let resampler = if src_rate != out_rate {
            Some(SincResampler::new(src_rate, out_rate, out_channels))
        } else {
            None
        };

        let mut pb = Self {
            reader,
            decoder,
            track_id,
            src_rate,
            src_channels,
            resampler,
            eof: false,
        };

        if start_secs > 0.05 {
            pb.seek(start_secs)
                .map_err(|e| format!("初始定位失败: {e}"))?;
        }
        Ok(pb)
    }

    /// 返回下一块交错 f32 样本（设备声道数）；None 表示播放结束。
    fn next_chunk(&mut self) -> Option<Vec<f32>> {
        loop {
            if self.eof {
                return None;
            }
            let packet = match self.reader.next_packet() {
                Ok(p) => p,
                Err(SymphoniaError::IoError(ref e))
                    if e.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    self.eof = true;
                    return None;
                }
                Err(SymphoniaError::ResetRequired) => {
                    self.eof = true;
                    return None;
                }
                Err(e) => {
                    crate::dlog(&format!("DECODE_READ_ERROR {e}"));
                    self.eof = true;
                    return None;
                }
            };
            if packet.track_id() != self.track_id {
                continue;
            }
            let decoded = match self.decoder.decode(&packet) {
                Ok(d) => d,
                Err(e) => {
                    crate::dlog(&format!("DECODE_ERROR {e}"));
                    continue;
                }
            };
            let spec = *decoded.spec();
            let frames = decoded.frames();
            if frames == 0 {
                continue;
            }
            let mut sb: SampleBuffer<f32> = SampleBuffer::new(frames as u64, spec);
            sb.copy_interleaved_ref(decoded);
            let src_ch = spec.channels.count();
            let interleaved = sb.samples();
            match self.resampler.as_mut() {
                Some(rs) => {
                    let out = rs.process(interleaved, src_ch);
                    if out.is_empty() {
                        continue;
                    }
                    return Some(out);
                }
                None => {
                    // 环形缓冲固定为立体声
                    let out_ch = 2usize;
                    if src_ch == out_ch {
                        return Some(interleaved.to_vec());
                    }
                    let mut out = Vec::with_capacity(frames * out_ch);
                    for f in 0..frames {
                        for c in 0..out_ch {
                            out.push(if src_ch == 1 {
                                interleaved[f]
                            } else if c < src_ch {
                                interleaved[f * src_ch + c]
                            } else {
                                0.0
                            });
                        }
                    }
                    return Some(out);
                }
            }
        }
    }

    fn seek(&mut self, secs: f64) -> Result<f64, SymphoniaError> {
        let time = Time::new(secs as u64, secs.fract());
        let tb: Option<TimeBase> = self
            .reader
            .tracks()
            .iter()
            .find(|t| t.id == self.track_id)
            .and_then(|t| t.codec_params.time_base);
        let seeked = self.reader.seek(
            SeekMode::Accurate,
            SeekTo::Time {
                time,
                track_id: None,
            },
        )?;
        self.decoder.reset();
        if let Some(r) = self.resampler.as_mut() {
            r.reset();
        }
        self.eof = false;
        Ok(ts_to_secs(seeked.actual_ts, tb))
    }
}

fn ts_to_secs(ts: u64, tb: Option<TimeBase>) -> f64 {
    match tb {
        Some(tb) => {
            let t = tb.calc_time(ts);
            t.seconds as f64 + t.frac
        }
        None => 0.0,
    }
}

fn decoder_loop(
    mut prod: HeapProd<f32>,
    shared: Arc<Shared>,
    rx: Receiver<Cmd>,
    on_end: Arc<dyn Fn() + Send + Sync>,
) {
    let mut current: Option<Playback> = None;
    let mut pending: Vec<f32> = Vec::new();
    let mut pending_pos = 0usize;

    loop {
        // 取命令：完全空闲时阻塞等待，播放中用非阻塞（后到的覆盖先到的）
        let idle = current.is_none() && pending_pos >= pending.len();
        let mut last_cmd: Option<Cmd> = None;
        if idle {
            match rx.recv_timeout(Duration::from_millis(120)) {
                Ok(c) => last_cmd = Some(c),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
            }
        } else {
            loop {
                match rx.try_recv() {
                    Ok(c) => last_cmd = Some(c),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return,
                }
            }
        }
        if let Some(cmd) = last_cmd {
            match cmd {
                Cmd::Stop => {
                    current = None;
                    pending.clear();
                    pending_pos = 0;
                    shared.playing.store(false, Ordering::Relaxed);
                    shared.paused.store(true, Ordering::Relaxed);
                    request_flush(&shared);
                }
                Cmd::Seek(secs) => {
                    if let Some(pb) = current.as_mut() {
                        request_flush(&shared);
                        wait_flush(&shared);
                        match pb.seek(secs) {
                            Ok(actual) => {
                                shared
                                    .seek_base_ms
                                    .store((actual * 1000.0) as u64, Ordering::Relaxed);
                                shared.frames_played.store(0, Ordering::Relaxed);
                                pending.clear();
                                pending_pos = 0;
                                crate::dlog(&format!(
                                    "SEEK_OK target={secs:.2} actual={actual:.2}"
                                ));
                            }
                            Err(e) => crate::dlog(&format!("SEEK_FAIL {e}")),
                        }
                    }
                }
                Cmd::Load {
                    path,
                    start,
                    autoplay,
                    req_ms,
                } => {
                    // 先让旧曲目淡出（增益斜坡 100ms 走完）再清缓冲换曲，硬切会留下爆音
                    if current.is_some() && !shared.paused.load(Ordering::Relaxed) {
                        shared.fade_out.store(true, Ordering::Relaxed);
                        std::thread::sleep(Duration::from_millis(105));
                    }
                    request_flush(&shared);
                    wait_flush(&shared);
                    let t_open = crate::now_ms();
                    let rate = shared.out_rate.load(Ordering::Relaxed);
                    let ch = shared.out_channels.load(Ordering::Relaxed) as usize;
                    match Playback::open(&path, start, rate, ch) {
                        Ok(pb) => {
                            crate::dlog(&format!(
                                "TRACK_LOAD src_rate={} src_ch={} start={start:.2} req_ms={req_ms:.0} open_ms={:.0} total_ms={:.0}",
                                pb.src_rate,
                                pb.src_channels,
                                crate::now_ms() - t_open,
                                crate::now_ms() - req_ms
                            ));
                            shared
                                .seek_base_ms
                                .store((start * 1000.0) as u64, Ordering::Relaxed);
                            shared.frames_played.store(0, Ordering::Relaxed);
                            shared.paused.store(!autoplay, Ordering::Relaxed);
                            shared.playing.store(true, Ordering::Relaxed);
                            pending.clear();
                            pending_pos = 0;
                            current = Some(pb);
                        }
                        Err(e) => {
                            crate::dlog(&format!("TRACK_LOAD_FAIL {e}"));
                            shared.playing.store(false, Ordering::Relaxed);
                            shared.paused.store(true, Ordering::Relaxed);
                            current = None;
                        }
                    }
                }
            }
        }

        if current.is_none() {
            continue;
        }

        // 上一块没推完的样本先推完，再解码下一块
        if pending_pos >= pending.len() {
            pending.clear();
            pending_pos = 0;
            let next = current.as_mut().and_then(|pb| pb.next_chunk());
            match next {
                Some(chunk) => pending = chunk,
                None => {
                    current = None;
                    shared.playing.store(false, Ordering::Relaxed);
                    on_end();
                    continue;
                }
            }
        }

        if prod.vacant_len() < 2048 {
            std::thread::sleep(Duration::from_millis(3));
            continue;
        }
        let n = prod.push_slice(&pending[pending_pos..]);
        pending_pos += n;
        if n == 0 {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

fn request_flush(shared: &Shared) {
    shared.flush_gen.fetch_add(1, Ordering::Release);
}

fn wait_flush(shared: &Shared) {
    let want = shared.flush_gen.load(Ordering::Acquire);
    let start = Instant::now();
    while shared.flush_done.load(Ordering::Acquire) != want {
        if start.elapsed() > Duration::from_millis(150) {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}
