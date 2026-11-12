fn main() {
    // 深色控件样式：LineEdit / Slider 等标准组件跟随紫色深色基调
    slint_build::compile_with_config(
        "ui/app.slint",
        slint_build::CompilerConfiguration::new().with_style("fluent-dark".into()),
    )
    .unwrap();
}
