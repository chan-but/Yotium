//! 固定比率的窗函数 sinc 重采样器（流式）。
//!
//! 只在文件采样率与设备采样率不一致时启用。采用 64 抽头、1024 相位、
//! Blackman 窗的带限 sinc 插值，截止频率随下采样比率收紧，避免混叠，
//! 目标是明显高于线性插值的音质，同时开销可控（每输出帧仅查表乘加）。

const TAPS: usize = 64;
const PHASES: usize = 1024;
const HALF: usize = TAPS / 2;

pub struct SincResampler {
    ratio: f64,
    /// [phase][tap]
    kernel: Vec<f32>,
    /// 每个输出通道的输入历史
    buf: Vec<Vec<f32>>,
    /// buf[0] 对应的绝对输入帧号
    buf_origin: i64,
    /// 下一个输出帧对应的绝对输入位置（浮点）
    pos: f64,
    channels: usize,
}

impl SincResampler {
    pub fn new(in_rate: u32, out_rate: u32, channels: usize) -> Self {
        let channels = channels.max(1);
        let ratio = in_rate as f64 / out_rate as f64;
        // 下采样时按比率收紧截止频率，防止混叠
        let cutoff = 0.94 * if ratio > 1.0 { 1.0 / ratio } else { 1.0 };
        let mut kernel = vec![0.0f32; PHASES * TAPS];
        for p in 0..PHASES {
            let frac = p as f64 / PHASES as f64;
            let mut sum = 0.0f64;
            for j in 0..TAPS {
                let x = frac + HALF as f64 - 1.0 - j as f64;
                let w = blackman(x / HALF as f64);
                let arg = std::f64::consts::PI * cutoff * x;
                let s = if arg.abs() < 1e-9 {
                    cutoff
                } else {
                    cutoff * arg.sin() / arg
                };
                let v = (s * w) as f32;
                kernel[p * TAPS + j] = v;
                sum += v as f64;
            }
            // 归一化，保证直流增益为 1
            if sum.abs() > 1e-9 {
                let k = (1.0 / sum) as f32;
                for j in 0..TAPS {
                    kernel[p * TAPS + j] *= k;
                }
            }
        }

        Self {
            ratio,
            kernel,
            buf: vec![Vec::with_capacity(8192); channels],
            buf_origin: 0,
            pos: 0.0,
            channels,
        }
    }

    pub fn reset(&mut self) {
        for b in &mut self.buf {
            b.clear();
        }
        self.buf_origin = 0;
        self.pos = 0.0;
    }

    /// 输入交错 f32（in_channels 声道），返回交错 f32（self.channels 声道）。
    pub fn process(&mut self, input: &[f32], in_channels: usize) -> Vec<f32> {
        if in_channels == 0 || input.is_empty() {
            return Vec::new();
        }
        let frames = input.len() / in_channels;
        // 声道映射：单声道复制到所有输出声道；多声道只取前 N 个（音乐场景足够）
        for f in 0..frames {
            for c in 0..self.channels {
                let v = if in_channels == 1 {
                    input[f]
                } else if c < in_channels {
                    input[f * in_channels + c]
                } else {
                    0.0
                };
                self.buf[c].push(v);
            }
        }

        let total = self.buf_origin + self.buf[0].len() as i64;
        let mut out: Vec<f32> = Vec::with_capacity(
            (((total as f64 - self.pos) / self.ratio).max(0.0) as usize + 2) * self.channels,
        );
        while (self.pos.floor() as i64) + HALF as i64 + 1 <= total {
            let base = self.pos.floor() as i64;
            let frac = self.pos - base as f64;
            let mut phase = (frac * PHASES as f64) as usize;
            if phase >= PHASES {
                phase = PHASES - 1;
            }
            let k = &self.kernel[phase * TAPS..phase * TAPS + TAPS];
            let start = base - HALF as i64 + 1;
            let mut acc = [0.0f32; 2];
            for (j, w) in k.iter().enumerate() {
                let idx = (start + j as i64) - self.buf_origin;
                if idx < 0 {
                    continue;
                }
                for c in 0..self.channels.min(2) {
                    acc[c] += self.buf[c][idx as usize] * *w;
                }
            }
            for c in 0..self.channels {
                out.push(acc[c]);
            }
            self.pos += self.ratio;
        }

        // 丢弃已经不再被滤波器窗口引用的输入帧
        let consumed = (self.pos.floor() as i64 - HALF as i64 - 1 - self.buf_origin).max(0) as usize;
        if consumed > 0 {
            let consumed = consumed.min(self.buf[0].len());
            for b in &mut self.buf {
                b.drain(0..consumed);
            }
            self.buf_origin += consumed as i64;
        }
        out
    }
}

fn blackman(x: f64) -> f64 {
    if x <= -1.0 || x >= 1.0 {
        return 0.0;
    }
    let t = std::f64::consts::PI * (x + 1.0);
    0.42 - 0.5 * (t).cos() + 0.08 * (2.0 * t).cos()
}
