//! 生成一个用于压力测试的本地音乐库（开发工具，不随播放器发布）。
//!
//! 用法：mklib <输出目录> <mp3样本> <flac样本> <wav样本> [曲目数]
//! 每个曲目都会被写入不同的标题/艺术家/专辑、内嵌 1000x1000 封面与 LRC 歌词。

use image::codecs::jpeg::JpegEncoder;
use lofty::config::WriteOptions;
use lofty::picture::{MimeType, Picture, PictureType};
use lofty::prelude::*;
use lofty::tag::{ItemKey, Tag};
use std::io::Cursor;
use std::path::Path;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() == 3 && args[1] == "--check" {
        let tagged = lofty::read_from_path(&args[2]).unwrap();
        let tag = tagged.primary_tag().or_else(|| tagged.first_tag());
        match tag {
            Some(t) => {
                println!("tag_type={:?} items={}", t.tag_type(), t.items().count());
                for it in t.items() {
                    println!("  {:?} = {:?}", it.key(), it.value().text().map(|s| s.chars().take(40).collect::<String>()));
                }
                println!("lyrics_get_string={:?}", t.get_string(ItemKey::Lyrics).map(|s| s.chars().take(40).collect::<String>()));
            }
            None => println!("no tag"),
        }
        return;
    }
    if args.len() < 5 {
        eprintln!("usage: mklib <out_dir> <mp3> <flac> <wav> [count]");
        std::process::exit(1);
    }
    let out = Path::new(&args[1]);
    let sources = [&args[2], &args[3], &args[4]];
    let count: usize = args.get(5).and_then(|s| s.parse().ok()).unwrap_or(120);
    std::fs::create_dir_all(out).unwrap();

    for i in 0..count {
        let src = sources[i % sources.len()];
        let ext = Path::new(src).extension().unwrap().to_string_lossy().to_string();
        let dst = out.join(format!("track_{i:03}.{ext}"));
        std::fs::copy(src, &dst).unwrap();

        let cover = make_cover(i);
        let lyrics = make_lyrics(i);
        let title = format!("曲目 {:03} · {}", i + 1, hue_name(i));
        let artist = format!("艺术家 {:02}", i % 17 + 1);
        let album = format!("专辑 {:02}", i % 9 + 1);
        match write_tags(&dst, &title, &artist, &album, &cover, &lyrics) {
            Ok(()) => {}
            Err(e) => eprintln!("write tags failed for {}: {e}", dst.display()),
        }
        if i % 20 == 0 {
            println!("generated {i}/{count}");
        }
    }
    println!("done: {count} tracks in {}", out.display());
}

fn hue_name(i: usize) -> &'static str {
    const NAMES: [&str; 8] = [
        "Dawn", "Ember", "Tide", "Moss", "Violet", "Amber", "Frost", "Noon",
    ];
    NAMES[i % NAMES.len()]
}

fn make_cover(i: usize) -> Vec<u8> {
    let w = 1000u32;
    let h = 1000u32;
    let mut img = image::RgbImage::new(w, h);
    let hue = (i as f32 * 37.0) % 360.0;
    let (r0, g0, b0) = hsv(hue, 0.72, 0.42);
    let (r1, g1, b1) = hsv((hue + 55.0) % 360.0, 0.85, 0.92);
    let cx = (i % 7) as f32 / 7.0;
    for y in 0..h {
        for x in 0..w {
            let t = (x as f32 / w as f32) * 0.6 + (y as f32 / h as f32) * 0.4;
            let mut r = r0 as f32 + (r1 as f32 - r0 as f32) * t;
            let mut g = g0 as f32 + (g1 as f32 - g0 as f32) * t;
            let mut b = b0 as f32 + (b1 as f32 - b0 as f32) * t;
            // 加一个圆形光斑，让不同封面差异更大，避免被图像去重
            let dx = (x as f32 / w as f32) - cx;
            let dy = (y as f32 / h as f32) - 0.4;
            let d = (dx * dx + dy * dy).sqrt();
            let glow = (1.0 - d * 2.6).max(0.0) * 70.0;
            r = (r + glow).min(255.0);
            g = (g + glow).min(255.0);
            b = (b + glow).min(255.0);
            img.put_pixel(x, y, image::Rgb([r as u8, g as u8, b as u8]));
        }
    }
    let mut buf: Vec<u8> = Vec::new();
    let mut cur = Cursor::new(&mut buf);
    JpegEncoder::new_with_quality(&mut cur, 86)
        .encode_image(&img)
        .unwrap();
    buf
}

fn hsv(h: f32, s: f32, v: f32) -> (u8, u8, u8) {
    let c = v * s;
    let hp = h / 60.0;
    let x = c * (1.0 - ((hp % 2.0) - 1.0).abs());
    let (r1, g1, b1) = match hp as i32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = v - c;
    (
        ((r1 + m) * 255.0) as u8,
        ((g1 + m) * 255.0) as u8,
        ((b1 + m) * 255.0) as u8,
    )
}

fn make_lyrics(i: usize) -> String {
    let mut s = String::new();
    s.push_str(&format!("[00:00.00]{}\n", hue_name(i)));
    for line in 1..=12 {
        let t = line * 5;
        s.push_str(&format!(
            "[{:02}:{:02}.00]第 {} 行歌词，用于验证滚动与高亮 {} \n",
            t / 60,
            t % 60,
            line,
            i
        ));
    }
    s
}

fn write_tags(
    path: &Path,
    title: &str,
    artist: &str,
    album: &str,
    cover: &[u8],
    lyrics: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut tagged = lofty::read_from_path(path)?;
    let tag_type = tagged.primary_tag_type();
    let mut tag = Tag::new(tag_type);
    tag.set_title(title.to_string());
    tag.set_artist(artist.to_string());
    tag.set_album(album.to_string());
    tag.push_picture(
        Picture::unchecked(cover.to_vec())
            .pic_type(PictureType::CoverFront)
            .mime_type(MimeType::Jpeg)
            .build(),
    );
    match tag_type {
        lofty::tag::TagType::Id3v2 => {
            tag.insert_text(ItemKey::UnsyncLyrics, lyrics.to_string());
        }
        _ => {
            tag.insert_text(ItemKey::Lyrics, lyrics.to_string());
        }
    }
    tagged.insert_tag(tag);
    tagged.save_to_path(path, WriteOptions::default())?;
    Ok(())
}
