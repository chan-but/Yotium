use std::path::PathBuf;
use std::process::Command;

fn main() {
    // 深色控件样式：LineEdit / Slider 等标准组件跟随紫色深色基调
    slint_build::compile_with_config(
        "ui/app.slint",
        slint_build::CompilerConfiguration::new().with_style("fluent-dark".into()),
    )
    .unwrap();
    embed_exe_icon();
}

/// 把 assets/tray.ico 嵌进 exe 资源：资源管理器里的程序图标、任务栏与窗口图标都取自它
fn embed_exe_icon() {
    println!("cargo:rerun-if-changed=assets/tray.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let Some(rc) = find_rc() else {
        println!("cargo:warning=rc.exe 未找到，跳过 exe 图标嵌入");
        return;
    };
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let ico = PathBuf::from("assets/tray.ico");
    let ico = ico
        .canonicalize()
        .unwrap_or(ico)
        .to_string_lossy()
        .replace('\\', "/")
        .replace("//?/", "");
    let rc_path = out.join("yotium.rc");
    let res_path = out.join("yotium.res");
    if std::fs::write(&rc_path, format!("1 ICON \"{ico}\"\n")).is_err() {
        return;
    }
    let ok = Command::new(rc)
        .arg("/nologo")
        .arg(format!("/fo{}", res_path.display()))
        .arg(&rc_path)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if ok {
        println!("cargo:rustc-link-arg={}", res_path.display());
    } else {
        println!("cargo:warning=rc.exe 编译图标资源失败，exe 将不带自定义图标");
    }
}

/// 依次尝试 RC 环境变量、Windows SDK（按版本倒序）下的 rc.exe
fn find_rc() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("RC") {
        let p = PathBuf::from(p);
        if p.exists() {
            return Some(p);
        }
    }
    let arch = match std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "arm64",
        Ok("x86") => "x86",
        _ => "x64",
    };
    let kits = PathBuf::from("C:/Program Files (x86)/Windows Kits/10/bin");
    let mut versions: Vec<PathBuf> = std::fs::read_dir(&kits)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir())
        .collect();
    versions.sort();
    for v in versions.into_iter().rev() {
        let p = v.join(arch).join("rc.exe");
        if p.exists() {
            return Some(p);
        }
    }
    None
}
