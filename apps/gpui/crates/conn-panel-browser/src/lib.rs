//! Collaborative Browser panel, declarative native-chrome browser, isolated web surfaces,
//! bundled/Orbit web-panel host (`WebPanelHost`, `WebBridge`, `web_host_bridge`),
//! preview-host driver wiring, and Annotator surface hit-testing for Conn Desktop.

pub mod addons;
mod address;
pub mod annotator_surfaces;
pub mod browser;
mod browser_context_menu;
pub mod browser_inline_logins;
pub mod browser_passkeys;
pub mod declarative_browser;
mod input;
pub mod isolated_surface;
pub mod local_page;
#[cfg(feature = "panel-api")]
pub mod nodes_relay;
pub mod orbit_tasks;
pub mod preview_host;
pub mod runtime_warmup;
mod screen_anchor;
pub mod web_bridge;
pub mod web_host_bridge;
mod web_keyboard;
pub mod web_panel;
mod web_pointer;

#[cfg(test)]
pub(crate) mod shots {
    use conn_theme::Tokens;
    use gpui_kit::{
        AnyWindowHandle, AppContext as _, Bounds, Context, Entity, HeadlessAppContext, Point,
        Render, Window, WindowBounds, WindowOptions, px, size,
    };

    pub(crate) fn tokens_for(theme: &str) -> Tokens {
        Tokens::derive(&conn_theme::theme_by_id(theme).expect("a built-in theme"))
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn context() -> HeadlessAppContext {
        HeadlessAppContext::with_platform(
            std::sync::Arc::new(gpui_apple::AppleTextSystem::new()),
            std::sync::Arc::new(conn_assets::superhero::AppAssets),
            gpui_kit::platform::current_headless_renderer,
        )
    }

    pub(crate) fn open<V: Render + 'static>(
        ctx: &mut HeadlessAppContext,
        tokens: &Tokens,
        (width, height): (f32, f32),
        build: impl FnOnce(&mut Window, &mut Context<'_, V>) -> V + 'static,
    ) -> (AnyWindowHandle, Entity<V>) {
        ctx.update(|cx| {
            gpui_kit::init(cx);
            conn_assets::fonts::register(cx);
            conn_ui::theme::apply_kit_theme(tokens, cx);
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Point::default(),
                        size(px(width), px(height)),
                    ))),
                    focus: false,
                    show: false,
                    ..Default::default()
                },
                cx,
                |window, cx| cx.new(|cx| build(window, cx)),
            )
            .expect("a window")
        })
    }
}
