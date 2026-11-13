//! 播放队列：列表顺序、随机播放、循环模式。
//!
//! 队列只存 track id，真正的元数据仍从 DB 按需取，避免队列里复制一份字符串。

use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Repeat {
    Off,
    All,
    One,
}

impl Repeat {
    pub fn code(self) -> i32 {
        match self {
            Repeat::Off => 0,
            Repeat::All => 1,
            Repeat::One => 2,
        }
    }

    pub fn from_code(c: i32) -> Self {
        match c {
            0 => Repeat::Off,
            2 => Repeat::One,
            _ => Repeat::All,
        }
    }
}

static SEED_SEQ: AtomicU64 = AtomicU64::new(0);

/// 随机洗牌的种子。
///
/// 之前用的是写死的常量，结果是**每次启动的随机顺序完全一样**（同一份曲库
/// 永远得到同一个排列）。sylvakru 的做法是每次 `shuffle()` 新建一个
/// 熵种子随机源，这里对齐：时间 + 自增序号 + 栈地址，再用 splitmix64 打散。
fn fresh_seed() -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let seq = SEED_SEQ.fetch_add(1, Ordering::Relaxed);
    let local = 0u8;
    let mut x = nanos
        ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ (&local as *const u8 as u64).rotate_left(17);
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^= x >> 31;
    if x == 0 {
        1
    } else {
        x
    }
}

pub struct Queue {
    /// 曲库顺序（横向列表的下标与它一致）
    pub ids: Vec<i64>,
    /// 实际播放顺序：ids 的下标排列
    order: Vec<usize>,
    pos: usize,
    pub shuffle: bool,
    pub repeat: Repeat,
    rng: u64,
}

impl Queue {
    pub fn new() -> Self {
        Self {
            ids: Vec::new(),
            order: Vec::new(),
            pos: 0,
            shuffle: false,
            repeat: Repeat::All,
            rng: fresh_seed(),
        }
    }

    pub fn len(&self) -> usize {
        self.ids.len()
    }

    pub fn current(&self) -> Option<i64> {
        self.order.get(self.pos).map(|&i| self.ids[i])
    }

    /// 当前曲目在曲库顺序中的下标（用于列表高亮）
    pub fn current_id_index(&self) -> Option<usize> {
        self.order.get(self.pos).copied()
    }

    /// 按实际播放顺序（随机模式下即为打乱后的顺序）返回 track id
    pub fn order_ids(&self) -> Vec<i64> {
        self.order.iter().map(|&i| self.ids[i]).collect()
    }

    /// 当前曲目在播放顺序里的位置（队列浮层高亮用）
    pub fn current_pos(&self) -> usize {
        self.pos
    }

    /// 跳到播放顺序中的第 pos 个
    pub fn jump_to_index(&mut self, pos: usize) -> Option<i64> {
        if pos >= self.order.len() {
            return None;
        }
        self.pos = pos;
        self.current()
    }

    /// 曲库变化时同步 id 列表；内容一致时不动（不打断正在播放的顺序）
    pub fn sync_ids(&mut self, ids: Vec<i64>) {
        if ids == self.ids {
            return;
        }
        let cur = self.current();
        self.ids = ids;
        self.order = (0..self.ids.len()).collect();
        self.pos = cur
            .and_then(|c| self.ids.iter().position(|&x| x == c))
            .unwrap_or(0);
        if self.shuffle && !self.order.is_empty() {
            self.shuffle_from_current();
        }
    }

    pub fn jump_to_id(&mut self, id: i64) -> bool {
        match self.order.iter().position(|&i| self.ids[i] == id) {
            Some(p) => {
                self.pos = p;
                true
            }
            None => false,
        }
    }

    /// 「下一首播放」：把 id 插到当前曲目之后（已在队里则挪过来，不重复）。
    pub fn insert_next(&mut self, id: i64) {
        let idx = match self.ids.iter().position(|&x| x == id) {
            Some(i) => i,
            None => {
                self.ids.push(id);
                self.ids.len() - 1
            }
        };
        if let Some(p) = self.order.iter().position(|&i| i == idx) {
            if p == self.pos {
                return;
            }
            self.order.remove(p);
            if p < self.pos {
                self.pos -= 1;
            }
        }
        let at = (self.pos + 1).min(self.order.len());
        self.order.insert(at, idx);
    }

    /// 「加入播放队列」：放到队尾（已在队里则挪到队尾，不重复）。
    pub fn push_back(&mut self, id: i64) {
        let idx = match self.ids.iter().position(|&x| x == id) {
            Some(i) => i,
            None => {
                self.ids.push(id);
                self.ids.len() - 1
            }
        };
        if let Some(p) = self.order.iter().position(|&i| i == idx) {
            if p == self.pos {
                return;
            }
            self.order.remove(p);
            if p < self.pos {
                self.pos -= 1;
            }
        }
        self.order.push(idx);
    }

    pub fn set_shuffle(&mut self, on: bool) {
        if on == self.shuffle {
            return;
        }
        self.shuffle = on;
        if on {
            self.shuffle_from_current();
        } else {
            let cur = self.order.get(self.pos).copied();
            self.order = (0..self.ids.len()).collect();
            self.pos = cur.unwrap_or(0);
        }
    }

    /// 打乱顺序，把当前曲目留在队首，保证 next 立刻换到别的曲目。
    /// 每次洗牌都重新取种，和 sylvakru 每次 `shuffle()` 新建随机源一致：
    /// 反复开关随机 / 重新开一轮不会又得到同一个排列。
    fn shuffle_from_current(&mut self) {
        let n = self.order.len();
        if n <= 1 {
            self.pos = 0;
            return;
        }
        self.rng = fresh_seed();
        let cur = self.order[self.pos];
        let mut rest: Vec<usize> = self.order.iter().copied().filter(|&x| x != cur).collect();
        for i in (1..rest.len()).rev() {
            let j = (self.next_rand() % (i as u64 + 1)) as usize;
            rest.swap(i, j);
        }
        let mut order = Vec::with_capacity(n);
        order.push(cur);
        order.extend(rest);
        self.order = order;
        self.pos = 0;
    }

    fn next_rand(&mut self) -> u64 {
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng = x;
        x
    }

    /// 下一首。auto=true 表示是自然播完触发（受单曲循环影响）
    pub fn next(&mut self, auto: bool) -> Option<i64> {
        if self.ids.is_empty() {
            return None;
        }
        if auto && self.repeat == Repeat::One {
            return self.current();
        }
        if self.pos + 1 < self.order.len() {
            self.pos += 1;
            return self.current();
        }
        if self.repeat == Repeat::Off {
            return None;
        }
        self.pos = 0;
        self.current()
    }

    pub fn prev(&mut self) -> Option<i64> {
        if self.ids.is_empty() {
            return None;
        }
        if self.pos == 0 {
            self.pos = self.order.len() - 1;
        } else {
            self.pos -= 1;
        }
        self.current()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(n: i64) -> Queue {
        let mut q = Queue::new();
        q.set_shuffle(false);
        q.sync_ids((0..n).collect());
        q.jump_to_id(0);
        q
    }

    #[test]
    fn repeat_off_stops_at_end() {
        let mut q = q(3);
        q.repeat = Repeat::Off;
        assert_eq!(q.next(true), Some(1));
        assert_eq!(q.next(true), Some(2));
        assert_eq!(q.next(true), None);
    }

    #[test]
    fn repeat_all_wraps() {
        let mut q = q(3);
        q.repeat = Repeat::All;
        q.next(true);
        q.next(true);
        assert_eq!(q.next(true), Some(0));
    }

    #[test]
    fn repeat_one_repeats_only_on_auto() {
        let mut q = q(3);
        q.repeat = Repeat::One;
        q.jump_to_id(1);
        assert_eq!(q.next(true), Some(1));
        assert_eq!(q.next(false), Some(2));
    }

    #[test]
    fn shuffle_visits_every_track_once_then_wraps() {
        let mut q = q(50);
        q.set_shuffle(true);
        let start = q.current().unwrap();
        let mut seen = vec![start];
        for _ in 0..49 {
            seen.push(q.next(true).unwrap());
        }
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), 50);
        assert_eq!(q.next(true), Some(start));
    }

    #[test]
    fn shuffle_order_differs_across_sessions() {
        // 以前用写死的种子，两次「冷启动」会得到完全相同的随机顺序
        let mut a = q(12);
        let mut b = q(12);
        a.set_shuffle(true);
        b.set_shuffle(true);
        assert_ne!(a.order_ids(), b.order_ids());
    }

    #[test]
    fn insert_next_plays_that_track_next() {
        let mut q = q(5);
        q.insert_next(4);
        assert_eq!(q.next(false), Some(4));
    }

    #[test]
    fn push_back_lands_at_queue_end() {
        let mut q = q(5);
        q.push_back(3);
        assert_eq!(q.len(), 5);
        assert_eq!(q.order_ids().last().copied(), Some(3));
        let ids = q.order_ids();
        assert_eq!(ids.len(), 5);
        assert_eq!(ids.iter().filter(|&&x| x == 3).count(), 1);
    }

    #[test]
    fn shuffle_order_differs_when_toggled_again() {
        let mut q = q(12);
        q.set_shuffle(true);
        let first = q.order_ids();
        q.set_shuffle(false);
        q.set_shuffle(true);
        assert_ne!(first, q.order_ids());
    }
}
