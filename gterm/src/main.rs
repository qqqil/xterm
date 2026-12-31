//! gterm —— 基于 cpui + rio-vt + portable-pty 的终端管理器。
//!
//! 用法：
//!   gterm                                  正常启动
//!   GTERM_PROBE=1 gterm                    开发用：自动执行探测命令并打印帧统计
//!   GTERM_FLOOD=100000 gterm               开发用：向第一个会话灌入大量带色输出

mod app;
mod clipboard;
mod cmdwatch;
mod config;
mod dev;
mod input;
mod layout;
mod links;
mod session;
mod theme;
mod view;

fn main() -> Result<(), cpui::Error> {
    let harness = dev::DevHarness::from_env();
    let probe = harness.enabled();

    let settings = config::load_settings();
    let (fonts, loaded_fonts) = theme::build_fonts(&settings);
    eprintln!("[gterm] 字体: {loaded_fonts:?}");

    let options = cpui::Options::new("gterm")
        .size(1180, 720)
        .min_size(640, 400)
        .fonts(fonts);

    cpui::run(
        options,
        app::Gterm::new(settings, loaded_fonts, harness, probe),
    )
}
