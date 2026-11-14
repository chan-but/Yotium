//! 极简 HTTP(S) GET（WinHTTP）+ 最小 JSON 解析。
//!
//! 不新增任何 crate：只调用系统自带的 winhttp.dll / kernel32.dll。

use std::ffi::c_void;

type Handle = *mut c_void;

const ACCESS_TYPE_DEFAULT_PROXY: u32 = 0;
const FLAG_SECURE: u32 = 0x0080_0000;
const QUERY_STATUS_CODE: u32 = 19;
const QUERY_FLAG_NUMBER: u32 = 0x2000_0000;
const OPTION_REDIRECT_POLICY: u32 = 88;
const REDIRECT_POLICY_MAX_ALLOWED: u32 = 3;
const ERROR_INSUFFICIENT_BUFFER: u32 = 122;

#[link(name = "winhttp")]
extern "system" {
    fn WinHttpOpen(
        agent: *const u16,
        access_type: u32,
        proxy: *const u16,
        bypass: *const u16,
        flags: u32,
    ) -> Handle;
    fn WinHttpConnect(session: Handle, server: *const u16, port: u16, reserved: u32) -> Handle;
    fn WinHttpOpenRequest(
        connect: Handle,
        verb: *const u16,
        object: *const u16,
        version: *const u16,
        referrer: *const u16,
        accept_types: *const *const u16,
        flags: u32,
    ) -> Handle;
    fn WinHttpSetTimeouts(h: Handle, resolve: i32, connect: i32, send: i32, receive: i32) -> i32;
    fn WinHttpSetOption(h: Handle, option: u32, buffer: *mut c_void, len: u32) -> i32;
    fn WinHttpSendRequest(
        h: Handle,
        headers: *const u16,
        headers_len: u32,
        optional: *mut c_void,
        optional_len: u32,
        total_len: u32,
        context: usize,
    ) -> i32;
    fn WinHttpReceiveResponse(h: Handle, reserved: *mut c_void) -> i32;
    fn WinHttpQueryHeaders(
        h: Handle,
        info_level: u32,
        name: *const u16,
        buffer: *mut c_void,
        len: *mut u32,
        index: *mut u32,
    ) -> i32;
    fn WinHttpReadData(h: Handle, buffer: *mut c_void, to_read: u32, read: *mut u32) -> i32;
    fn WinHttpCloseHandle(h: Handle) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    fn GetLastError() -> u32;
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 拆 URL：https://host[:port]/path
fn split_url(url: &str) -> Result<(bool, String, u16, String), String> {
    let (secure, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(format!("不支持的 URL：{url}"));
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.parse::<u16>().map_err(|_| "端口非法".to_string())?),
        None => (authority.to_string(), if secure { 443 } else { 80 }),
    };
    if host.is_empty() {
        return Err(format!("URL 缺少主机：{url}"));
    }
    Ok((secure, host, port, path.to_string()))
}

/// 发一个 GET，返回响应体（仅 2xx）。
pub fn get(url: &str, timeout_ms: u32) -> Result<Vec<u8>, String> {
    get_with_headers(url, timeout_ms, &[])
}

/// 带自定义请求头的 GET（QQ 音乐歌词接口必须带 Referer）。
pub fn get_with_headers(
    url: &str,
    timeout_ms: u32,
    headers: &[(&str, &str)],
) -> Result<Vec<u8>, String> {
    let (secure, host, port, path) = split_url(url)?;
    let agent = wide("Yotium/0.1 (+https://github.com/yotium)");
    let hdr: String = headers
        .iter()
        .map(|(k, v)| format!("{k}: {v}\r\n"))
        .collect();
    let hdr = if hdr.is_empty() { None } else { Some(hdr) };
    unsafe {
        let session = WinHttpOpen(
            agent.as_ptr(),
            ACCESS_TYPE_DEFAULT_PROXY,
            std::ptr::null(),
            std::ptr::null(),
            0,
        );
        if session.is_null() {
            return Err("WinHttpOpen 失败".into());
        }
        let out = request(
            session,
            &host,
            port,
            &path,
            secure,
            timeout_ms,
            hdr.as_deref(),
        );
        WinHttpCloseHandle(session);
        out
    }
}

unsafe fn request(
    session: Handle,
    host: &str,
    port: u16,
    path: &str,
    secure: bool,
    timeout_ms: u32,
    headers: Option<&str>,
) -> Result<Vec<u8>, String> {
    let hostw = wide(host);
    let conn = WinHttpConnect(session, hostw.as_ptr(), port, 0);
    if conn.is_null() {
        return Err(format!("WinHttpConnect 失败：{host}"));
    }
    let result = (|| -> Result<Vec<u8>, String> {
        let verb = wide("GET");
        let obj = wide(path);
        let flags = if secure { FLAG_SECURE } else { 0 };
        let req = WinHttpOpenRequest(
            conn,
            verb.as_ptr(),
            obj.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            flags,
        );
        if req.is_null() {
            return Err("WinHttpOpenRequest 失败".into());
        }
        let out = (|| -> Result<Vec<u8>, String> {
            let t = timeout_ms as i32;
            WinHttpSetTimeouts(req, t, t, t, t * 2);
            let mut policy: u32 = REDIRECT_POLICY_MAX_ALLOWED;
            WinHttpSetOption(
                req,
                OPTION_REDIRECT_POLICY,
                &mut policy as *mut u32 as *mut c_void,
                4,
            );
            let hdrw = headers.map(wide);
            let (hp, hl) = match &hdrw {
                Some(h) => (h.as_ptr(), u32::MAX),
                None => (std::ptr::null(), 0),
            };
            if WinHttpSendRequest(req, hp, hl, std::ptr::null_mut(), 0, 0, 0) == 0 {
                return Err(format!("发送请求失败 ({})", GetLastError()));
            }
            if WinHttpReceiveResponse(req, std::ptr::null_mut()) == 0 {
                return Err(format!("接收响应失败 ({})", GetLastError()));
            }
            let mut status: u32 = 0;
            let mut len: u32 = 4;
            let _ = WinHttpQueryHeaders(
                req,
                QUERY_STATUS_CODE | QUERY_FLAG_NUMBER,
                std::ptr::null(),
                &mut status as *mut u32 as *mut c_void,
                &mut len,
                std::ptr::null_mut(),
            );
            if !(200..300).contains(&status) {
                return Err(format!("HTTP {status}"));
            }
            let mut out: Vec<u8> = Vec::new();
            let mut cap = 1usize << 20;
            loop {
                let mut buf = vec![0u8; cap];
                let mut read: u32 = 0;
                let ok = WinHttpReadData(req, buf.as_mut_ptr() as *mut c_void, cap as u32, &mut read);
                if ok == 0 {
                    let e = GetLastError();
                    if e == ERROR_INSUFFICIENT_BUFFER && cap < (16usize << 20) {
                        cap *= 4;
                        continue;
                    }
                    return Err(format!("读取响应失败 ({e})"));
                }
                if read == 0 {
                    break;
                }
                out.extend_from_slice(&buf[..read as usize]);
                if out.len() > (64usize << 20) {
                    return Err("响应过大".into());
                }
            }
            Ok(out)
        })();
        WinHttpCloseHandle(req);
        out
    })();
    WinHttpCloseHandle(conn);
    result
}

/// RFC 3986 百分号编码（保留 unreserved 与 URL 常用字符）
pub fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char)
            }
            b' ' => out.push_str("%20"),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

// ---------------- 最小 JSON ----------------

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Value>),
    Obj(Vec<(String, Value)>),
}

impl Value {
    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Obj(kv) => kv.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    pub fn idx(&self, i: usize) -> Option<&Value> {
        match self {
            Value::Arr(a) => a.get(i),
            _ => None,
        }
    }
    pub fn arr(&self) -> &[Value] {
        match self {
            Value::Arr(a) => a,
            _ => &[],
        }
    }
    pub fn str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }
    pub fn num(&self) -> Option<f64> {
        match self {
            Value::Num(n) => Some(*n),
            _ => None,
        }
    }
    pub fn bool(&self) -> bool {
        matches!(self, Value::Bool(true))
    }
    /// 字符串取不到时当作空串
    pub fn str_or_empty(&self) -> &str {
        self.str().unwrap_or("")
    }
}

pub fn parse(bytes: &[u8]) -> Result<Value, String> {
    let mut p = Parser { b: bytes, i: 0 };
    p.skip_ws();
    let v = p.value()?;
    p.skip_ws();
    Ok(v)
}

struct Parser<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }
    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ') | Some(b'\t') | Some(b'\n') | Some(b'\r')) {
            self.i += 1;
        }
    }
    fn value(&mut self) -> Result<Value, String> {
        self.skip_ws();
        match self.peek() {
            Some(b'{') => self.object(),
            Some(b'[') => self.array(),
            Some(b'"') => Ok(Value::Str(self.string()?)),
            Some(b't') => self.literal(b"true", Value::Bool(true)),
            Some(b'f') => self.literal(b"false", Value::Bool(false)),
            Some(b'n') => self.literal(b"null", Value::Null),
            Some(_) => self.number(),
            None => Err("JSON 意外结束".into()),
        }
    }
    fn literal(&mut self, lit: &[u8], v: Value) -> Result<Value, String> {
        if self.b[self.i..].starts_with(lit) {
            self.i += lit.len();
            Ok(v)
        } else {
            Err(format!("JSON 非法字面量 @{}", self.i))
        }
    }
    fn object(&mut self) -> Result<Value, String> {
        self.i += 1;
        let mut kv = Vec::new();
        loop {
            self.skip_ws();
            match self.peek() {
                Some(b'}') => {
                    self.i += 1;
                    break;
                }
                Some(b'"') => {
                    let k = self.string()?;
                    self.skip_ws();
                    if self.peek() != Some(b':') {
                        return Err("JSON 缺少冒号".into());
                    }
                    self.i += 1;
                    let v = self.value()?;
                    kv.push((k, v));
                    self.skip_ws();
                    match self.peek() {
                        Some(b',') => self.i += 1,
                        Some(b'}') => {
                            self.i += 1;
                            break;
                        }
                        _ => return Err("JSON 对象格式错误".into()),
                    }
                }
                _ => return Err("JSON 对象键缺失".into()),
            }
        }
        Ok(Value::Obj(kv))
    }
    fn array(&mut self) -> Result<Value, String> {
        self.i += 1;
        let mut items = Vec::new();
        loop {
            self.skip_ws();
            match self.peek() {
                Some(b']') => {
                    self.i += 1;
                    break;
                }
                Some(_) => {
                    items.push(self.value()?);
                    self.skip_ws();
                    match self.peek() {
                        Some(b',') => self.i += 1,
                        Some(b']') => {
                            self.i += 1;
                            break;
                        }
                        _ => return Err("JSON 数组格式错误".into()),
                    }
                }
                None => return Err("JSON 数组未结束".into()),
            }
        }
        Ok(Value::Arr(items))
    }
    fn string(&mut self) -> Result<String, String> {
        self.i += 1;
        let mut out = String::new();
        loop {
            let c = self.peek().ok_or("字符串未结束")?;
            self.i += 1;
            match c {
                b'"' => return Ok(out),
                b'\\' => {
                    let e = self.peek().ok_or("转义未结束")?;
                    self.i += 1;
                    match e {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let cp = self.hex4()?;
                            // 代理对
                            if (0xD800..0xDC00).contains(&cp) {
                                if self.peek() == Some(b'\\') {
                                    self.i += 1;
                                    if self.peek() == Some(b'u') {
                                        self.i += 1;
                                        let low = self.hex4()?;
                                        if (0xDC00..0xE000).contains(&low) {
                                            let c = 0x10000
                                                + ((cp - 0xD800) << 10)
                                                + (low - 0xDC00);
                                            out.push(
                                                char::from_u32(c).unwrap_or('\u{fffd}'),
                                            );
                                            continue;
                                        }
                                    }
                                }
                                out.push('\u{fffd}');
                            } else {
                                out.push(char::from_u32(cp).unwrap_or('\u{fffd}'));
                            }
                        }
                        _ => out.push('?'),
                    }
                }
                _ => {
                    // UTF-8 多字节：把原始字节收进来
                    let start = self.i - 1;
                    let len = utf8_len(c);
                    let end = (start + len).min(self.b.len());
                    self.i = end;
                    out.push_str(&String::from_utf8_lossy(&self.b[start..end]));
                }
            }
        }
    }
    fn hex4(&mut self) -> Result<u32, String> {
        if self.i + 4 > self.b.len() {
            return Err("\\u 转义不完整".into());
        }
        let s = std::str::from_utf8(&self.b[self.i..self.i + 4]).map_err(|_| "\\u 非法")?;
        let v = u32::from_str_radix(s, 16).map_err(|_| "\\u 非法")?;
        self.i += 4;
        Ok(v)
    }
    fn number(&mut self) -> Result<Value, String> {
        let start = self.i;
        while matches!(
            self.peek(),
            Some(b'-') | Some(b'+') | Some(b'.') | Some(b'e') | Some(b'E') | Some(b'0'..=b'9')
        ) {
            self.i += 1;
        }
        let s = std::str::from_utf8(&self.b[start..self.i]).map_err(|_| "数字非法")?;
        if s.is_empty() {
            return Err(format!("JSON 未知字符 @{start}"));
        }
        s.parse::<f64>().map(Value::Num).map_err(|_| format!("数字非法：{s}"))
    }
}

fn utf8_len(first: u8) -> usize {
    match first {
        0x00..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        _ => 4,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nested() {
        let src = br#"{"a":[1,2,{"b":"x\ny\u4e2d"}],"c":null,"d":true}"#;
        let v = parse(src).unwrap();
        assert_eq!(v.get("a").unwrap().idx(0).unwrap().num(), Some(1.0));
        assert_eq!(
            v.get("a").unwrap().idx(2).unwrap().get("b").unwrap().str(),
            Some("x\ny中")
        );
        assert_eq!(v.get("c"), Some(&Value::Null));
        assert!(v.get("d").unwrap().bool());
    }

    #[test]
    fn encodes() {
        assert_eq!(url_encode("a b&c"), "a%20b%26c");
    }
}
