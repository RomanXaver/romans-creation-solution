use std::path::PathBuf;

fn main() {
    env_logger::init();
    if let Err(err) = rcs::env::load_login_shell_env() {
        log::error!("failed to load login shell environment: {err:#}");
    }
    let folder = std::env::args_os().nth(1).map(PathBuf::from);
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            rcs::actions::bind_keys(cx);
            rcs::ui::app_view::open_main_window(folder, cx);
        });
}
