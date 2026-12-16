//! Spike 0-A: GPUI + Persian/RTL/bidi + ZWNJ + 10k virtual list test on Windows.

use gpui::{
    App, Application, Bounds, Context, SharedString, UniformListScrollHandle, Window,
    WindowBounds, WindowOptions, div, prelude::*, px, rgb, size, uniform_list,
};

struct RtlSpikeView {
    sample_bidi: SharedString,
    sample_zwnj: SharedString,
    items: Vec<SharedString>,
    scroll_handle: UniformListScrollHandle,
}

impl Render for RtlSpikeView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let items = self.items.clone();
        div()
            .flex()
            .flex_col()
            .gap_3()
            .bg(rgb(0x18181b))
            .text_color(rgb(0xf4f4f5))
            .size_full()
            .p_4()
            .child(div().text_lg().child("DigitalGhost 0-A: GPUI Persian/RTL Spike"))
            .child(div().child(self.sample_bidi.clone()))
            .child(div().child(self.sample_zwnj.clone()))
            .child(
                div().flex_1().min_h(px(200.0)).child(
                    uniform_list(
                        "items-10k",
                        items.len(),
                        move |range, _window, _cx| {
                            range
                                .map(|ix| div().px_2().py_1().child(items[ix].clone()))
                                .collect()
                        },
                    )
                    .track_scroll(&self.scroll_handle)
                    .size_full(),
                ),
            )
    }
}

fn main() {
    Application::with_platform(gpui_platform::current_platform(false)).run(|cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(820.0), px(560.0)), cx);
        let items: Vec<SharedString> = (0..10_000)
            .map(|i| format!("#{i} سلام دنیا — Test bidi item {i} با نیم‌فاصله").into())
            .collect();

        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            |_, cx| {
                cx.new(|_| RtlSpikeView {
                    sample_bidi: "سلام دنیا! این یک متن آزمایشی با DigitalGhost و عدد 123 است.".into(),
                    sample_zwnj: "می‌خواهم کتاب‌ها را برای تست نیم‌فاصله (ZWNJ) بررسی کنم.".into(),
                    items,
                    scroll_handle: UniformListScrollHandle::new(),
                })
            },
        )
        .detach();
    });
}
