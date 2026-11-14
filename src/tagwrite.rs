//! 标签写回：同目录临时文件 → lofty 写入 → 隐藏备份 → 原子替换。
//!
//! 任何一步失败都会删掉临时文件，原文件保持不动；备份只在替换前生成，
//! 目录 `.yotium_backup` 与备份文件都带隐藏属性，且同一文件只留一份。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use lofty::config::WriteOptions;
use lofty::picture::{Picture, PictureType};
use lofty::prelude::*;
use lofty::tag::items::Timestamp;
use lofty::tag::{ItemKey, Tag};

pub const BACKUP_DIR: &str = ".yotium_backup";

static SEQ: AtomicU32 = AtomicU32::new(0);

#[link(name = "kernel32")]
extern "system" {
    fn MoveFileExW(existing: *const u16, new_name: *const u16, flags: u32) -> i32;
    fn SetFileAttributesW(name: *const u16, attrs: u32) -> i32;
}

const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
const FILE_ATTRIBUTE_ARCHIVE: u32 = 0x20;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;

fn wide(p: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    p.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

fn hide(p: &Path, dir: bool) {
    let w = wide(p);
    let attrs = FILE_ATTRIBUTE_HIDDEN | if dir { FILE_ATTRIBUTE_DIRECTORY } else { FILE_ATTRIBUTE_ARCHIVE };
    unsafe {
        SetFileAttributesW(w.as_ptr(), attrs);
    }
}

fn replace_file(src: &Path, dst: &Path) -> bool {
    let s = wide(src);
    let d = wide(dst);
    unsafe {
        MoveFileExW(
            s.as_ptr(),
            d.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        ) != 0
    }
}

fn make_backup(path: &Path, parent: &Path, file_name: &str) -> Result<(), String> {
    let dir = parent.join(BACKUP_DIR);
    if !dir.exists() {
        fs::create_dir_all(&dir).map_err(|e| format!("创建备份目录失败：{e}"))?;
        hide(&dir, true);
    }
    let bak = dir.join(format!("{file_name}.bak"));
    if bak.exists() {
        return Ok(());
    }
    fs::copy(path, &bak).map_err(|e| format!("备份失败：{e}"))?;
    hide(&bak, false);
    Ok(())
}

/// 复制 → 改标签 → 备份 → 原子替换。
fn apply<F>(path: &Path, backup: bool, edit: F) -> Result<(), String>
where
    F: FnOnce(&mut Tag) -> Result<(), String>,
{
    let parent = path.parent().ok_or("路径没有父目录")?;
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or("文件名非法")?
        .to_string();
    let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
    let tmp = parent.join(format!(
        ".yotium-{}-{}.tmp{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
        if ext.is_empty() {
            String::new()
        } else {
            format!(".{ext}")
        }
    ));

    // 先显式探一次目录可写：失败时能分清是目录权限还是源文件读取问题
    std::fs::File::create(&tmp)
        .map_err(|e| format!("无法在歌曲目录创建临时文件（{}）：{e}", parent.display()))?;
    fs::copy(path, &tmp).map_err(|e| format!("复制到临时文件失败（{}）：{e}", path.display()))?;

    let result = (|| -> Result<(), String> {
        let mut tagged = lofty::read_from_path(&tmp).map_err(|e| format!("读取文件失败：{e}"))?;
        if tagged.primary_tag().is_none() && tagged.first_tag().is_none() {
            let t = Tag::new(tagged.primary_tag_type());
            tagged.insert_tag(t);
        }
        let has_primary = tagged.primary_tag().is_some();
        {
            let tag = if has_primary {
                tagged.primary_tag_mut().unwrap()
            } else {
                tagged.first_tag_mut().ok_or("无法创建标签")?
            };
            edit(tag)?;
        }
        tagged
            .save_to_path(&tmp, WriteOptions::default())
            .map_err(|e| format!("写入标签失败：{e}"))?;
        Ok(())
    })();

    if let Err(e) = result {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if backup {
        make_backup(path, parent, &file_name)?;
    }
    if !replace_file(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err("替换原文件失败（文件可能被占用）".into());
    }
    Ok(())
}

fn set_or_clear(tag: &mut Tag, value: &str, set: fn(&mut Tag, String), remove: fn(&mut Tag)) {
    let v = value.trim();
    if v.is_empty() {
        remove(tag);
    } else {
        set(tag, v.to_string());
    }
}

/// 写标题/艺术家/专辑/年份/音轨号（空值表示清掉该字段）。
pub fn write_fields(
    path: &Path,
    backup: bool,
    title: &str,
    artist: &str,
    album: &str,
    year: i32,
    track_no: i32,
) -> Result<(), String> {
    apply(path, backup, |tag| {
        set_or_clear(tag, title, Tag::set_title, Tag::remove_title);
        set_or_clear(tag, artist, Tag::set_artist, Tag::remove_artist);
        set_or_clear(tag, album, Tag::set_album, Tag::remove_album);
        if year > 0 {
            // Vorbis / RIFF 认 Year；ID3v2 只认 TDRC（RecordingDate）
            tag.insert_text(ItemKey::Year, year.to_string());
            tag.set_date(Timestamp { year: year as u16, ..Default::default() });
        } else {
            tag.remove_key(ItemKey::Year);
            tag.remove_date();
        }
        if track_no > 0 {
            tag.set_track(track_no as u32);
        } else {
            tag.remove_track();
        }
        Ok(())
    })
}

/// 写内嵌歌词；`None` 表示清空（同步与纯文本都清）。
pub fn write_lyrics(
    path: &Path,
    backup: bool,
    text: Option<&str>,
    synced: bool,
) -> Result<(), String> {
    apply(path, backup, |tag| {
        tag.remove_key(ItemKey::Lyrics);
        tag.remove_key(ItemKey::UnsyncLyrics);
        if let Some(t) = text {
            let key = if synced {
                ItemKey::Lyrics
            } else {
                ItemKey::UnsyncLyrics
            };
            tag.insert_text(key, t.to_string());
            // ID3v2 等只认 USLT 的格式：同步歌词回落到 UnsyncLyrics
            if synced && tag.get_string(ItemKey::Lyrics).is_none() {
                tag.insert_text(ItemKey::UnsyncLyrics, t.to_string());
            }
        }
        Ok(())
    })
}

/// 写内嵌封面；`None` 表示清空全部图片。
pub fn write_cover(path: &Path, backup: bool, bytes: Option<&[u8]>) -> Result<(), String> {
    apply(path, backup, |tag| {
        while !tag.pictures().is_empty() {
            tag.remove_picture(0);
        }
        if let Some(b) = bytes {
            let mut cur = std::io::Cursor::new(b);
            let mut pic = Picture::from_reader(&mut cur)
                .map_err(|e| format!("图片格式不支持：{e}"))?;
            pic.set_pic_type(PictureType::CoverFront);
            tag.push_picture(pic);
        }
        Ok(())
    })
}

/// 同目录生成 `.lrc`（先写临时文件再改名）。
pub fn write_lrc_sidecar(audio: &Path, text: &str) -> Result<PathBuf, String> {
    let lrc = audio.with_extension("lrc");
    let tmp = audio.with_extension("lrc.tmp");
    fs::write(&tmp, text.as_bytes()).map_err(|e| format!("写 .lrc 失败：{e}"))?;
    if fs::rename(&tmp, &lrc).is_err() {
        let _ = fs::remove_file(&tmp);
        return Err("生成 .lrc 失败".into());
    }
    Ok(lrc)
}
