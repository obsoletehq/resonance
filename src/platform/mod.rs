mod media_controls;

pub fn init(cx: &mut gpui::App) {
    media_controls::init(cx);
}

pub fn attach_window(window: &gpui::Window, cx: &mut gpui::App) {
    media_controls::attach_window(window, cx);
}
