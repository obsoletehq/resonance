//! `AppFrame.tsx`: where the sidebar, header, page, player and layers sit, and how they move.

use std::time::{Duration, Instant};

use gpui::{
    Animation, AnimationExt as _, AppContext as _, Context, DragMoveEvent, Entity, ExternalPaths,
    FocusHandle, InteractiveElement as _, IntoElement, Modifiers, MouseButton, MouseMoveEvent,
    ParentElement as _, PathBuilder, Pixels, PlatformInput, Render, Styled as _, Subscription,
    Window, canvas, div, point, prelude::FluentBuilder as _, px,
};

use super::{
    drag::drag_area,
    header::Header,
    layers::Layers,
    outlet::Outlet,
    sidebar::Sidebar,
    toasts::{self, ImportCard},
    window_controls::{uses_native_controls, window_controls_capsule, window_controls_notch},
};
use crate::{
    features::player::{Backdrop, BackdropSample},
    player::{Player, PlayerStatus},
    router::{Route, Router},
    state::{ArtworkPalette, Modals, has_artwork_background},
    theme::{self, ActiveTheme as _, layout, radius},
    util::ease,
};

const GAP: f32 = 6.;
const SLIDE: Duration = Duration::from_millis(280);

/// A 0..1 value easing towards open or closed over [`SLIDE`].
#[derive(Default)]
struct Slide {
    open: bool,
    from: f32,
    since: Option<Instant>,
}

impl Slide {
    /// The value now; asks for another frame while it moves.
    fn advance(&mut self, open: bool, window: &mut Window) -> f32 {
        if open != self.open {
            self.from = self.value();
            self.open = open;
            self.since = Some(Instant::now());
        }
        if self.since.is_some_and(|since| since.elapsed() < SLIDE) {
            window.request_animation_frame();
        } else {
            self.since = None;
        }
        self.value()
    }

    fn value(&self) -> f32 {
        let target = if self.open { 1. } else { 0. };
        let Some(since) = self.since else {
            return target;
        };
        let t = (since.elapsed().as_secs_f32() / SLIDE.as_secs_f32()).min(1.);
        self.from + (target - self.from) * ease::out_quint_ui()(t)
    }
}

/// The playback facts the frame's layout depends on.
#[derive(Clone, Default, PartialEq)]
struct Playing {
    mini_player: bool,
    has_track: bool,
    is_playing: bool,
    fullscreen: bool,
    cover_url: String,
}

fn playing(cx: &gpui::App) -> Playing {
    let player = Player::global(cx);
    let player = player.read(cx);
    let state = player.state();
    let track = player.current_track();
    let has_track = track.is_some();
    Playing {
        mini_player: has_track && state.status != PlayerStatus::Idle,
        has_track,
        is_playing: state.status == PlayerStatus::Playing,
        fullscreen: state.fullscreen,
        cover_url: track
            .map(|track| track.cover_url().to_owned())
            .unwrap_or_default(),
    }
}

/// The main window's content.
pub struct AppFrame {
    sidebar: Entity<Sidebar>,
    header: Entity<Header>,
    outlet: Entity<Outlet>,
    layers: Layers,
    artwork_backdrop: Backdrop,
    /// Takes the focus from text fields, so the shortcuts work again.
    focus: FocusHandle,
    playing: Playing,
    fullscreen: Slide,
    /// Whether the macOS titlebar and traffic lights are currently hidden under the player.
    #[cfg(target_os = "macos")]
    native_titlebar_hidden: bool,
    search_was_open: bool,
    pub(super) import_card: ImportCard,
    _subscriptions: Vec<Subscription>,
}

impl AppFrame {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let player = Player::global(cx);
        let modals = Modals::global(cx);
        let router = Router::global(cx);
        let artwork = ArtworkPalette::global(cx);
        let focus = cx.focus_handle();
        window.focus(&focus, cx);

        let layers = Layers::new(window, cx);
        let mut subscriptions = toasts::subscribe(cx);
        subscriptions.extend([
            cx.observe(&player, |this, _, cx| this.follow_player(cx)),
            cx.observe(&artwork, |_, _, cx| cx.notify()),
            cx.observe_in(&modals, window, |this, modals, window, cx| {
                let search = modals.read(cx).search_open;
                // the keys come back to the frame when the search field goes away
                if this.search_was_open && !search {
                    window.focus(&this.focus, cx);
                }
                this.search_was_open = search;
                cx.notify();
            }),
            cx.observe(&router, |_, _, cx| cx.notify()),
            cx.observe(&layers.drawer, |_, _, cx| cx.notify()),
            // a focused element that left the tree would swallow the shortcuts
            cx.on_focus_lost(window, |this, window, cx| window.focus(&this.focus, cx)),
        ]);

        Self {
            sidebar: cx.new(Sidebar::new),
            header: cx.new(Header::new),
            outlet: cx.new(|cx| Outlet::new(window, cx)),
            layers,
            artwork_backdrop: Backdrop::new(),
            focus,
            playing: playing(cx),
            fullscreen: Slide::default(),
            #[cfg(target_os = "macos")]
            native_titlebar_hidden: false,
            search_was_open: false,
            import_card: ImportCard::default(),
            _subscriptions: subscriptions,
        }
    }

    /// The mounted search panel.
    #[cfg(test)]
    pub(crate) fn search_panel(&self) -> gpui::AnyView {
        self.layers.overlays[0].clone()
    }

    /// Re-lays the frame out when the player appears or fullscreen changes; the 4 Hz position
    /// updates change nothing here.
    fn follow_player(&mut self, cx: &mut Context<Self>) {
        let now = playing(cx);
        if now == self.playing {
            return;
        }
        let opened = now.fullscreen && !self.playing.fullscreen;
        let stop_fullscreen = now.fullscreen && !now.has_track;
        self.playing = now;
        if stop_fullscreen {
            cx.defer(|cx| {
                Player::global(cx).update(cx, |player, cx| player.set_fullscreen(false, cx));
            });
        } else if opened {
            cx.defer(|cx| {
                Modals::global(cx).update(cx, |modals, cx| {
                    modals.set_right_drawer_open(false, cx);
                    modals.close_search(cx);
                });
            });
        }
        cx.notify();
    }
}

/// GPUI keeps hover off after a key press, and files dragged in from outside do not end that: the
/// drop zone would stay invisible and refuse the drop. A pointer move of our own does.
fn wake_hover(event: &DragMoveEvent<ExternalPaths>, window: &mut Window, cx: &mut gpui::App) {
    if !window.last_input_was_keyboard() {
        return;
    }
    let position = event.event.position;
    window.defer(cx, move |window, cx| {
        let moved = MouseMoveEvent {
            position,
            pressed_button: Some(MouseButton::Left),
            modifiers: Modifiers::default(),
        };
        window.dispatch_event(PlatformInput::MouseMove(moved), cx);
    });
}

/// The color outside the 14px arc of one corner of the page (GPUI clips children to rects,
/// not rounded rects). In artwork mode, samples the exact backdrop pixel + scrim behind the corner.
fn corner(
    right: bool,
    bottom: bool,
    color: gpui::Hsla,
    sample: Option<BackdropSample>,
) -> impl IntoElement {
    let r = f32::from(layout::PAGE_RADIUS);
    let paint = canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            let fill = match &sample {
                Some(sample) => {
                    let probe = point(
                        if right {
                            bounds.right() - px(r * 0.25)
                        } else {
                            bounds.left() + px(r * 0.25)
                        },
                        if bottom {
                            bounds.bottom() - px(r * 0.25)
                        } else {
                            bounds.top() + px(r * 0.25)
                        },
                    );
                    sample.sample_at(probe, window.viewport_size())
                }
                None => color,
            };
            let at = |x: f32, y: f32| {
                let x = if right { r - x } else { x };
                let y = if bottom { r - y } else { y };
                bounds.origin + point(px(x), px(y))
            };
            let mut path = PathBuilder::fill();
            // Half-pixel outward bleed avoids subpixel hairline seams along the page edge.
            path.move_to(at(-0.5, -0.5));
            path.line_to(at(r, -0.5));
            path.line_to(at(r, 0.));
            // mirrored once, the arc runs the other way
            path.arc_to(
                point(px(r), px(r)),
                px(0.),
                false,
                right != bottom,
                at(0., r),
            );
            path.line_to(at(-0.5, r));
            path.close();
            if let Ok(path) = path.build() {
                window.paint_path(path, fill);
            }
        },
    )
    .size_full();
    div()
        .absolute()
        .size(layout::PAGE_RADIUS)
        .map(|d| if right { d.right_0() } else { d.left_0() })
        .map(|d| if bottom { d.bottom_0() } else { d.top_0() })
        .child(paint)
}

impl AppFrame {
    /// The header, page, drawer and mini player.
    fn main_column(
        &mut self,
        width: Pixels,
        artwork_active: bool,
        backdrop_sample: Option<BackdropSample>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let colors = cx.colors().clone();
        let is_dark = cx.theme().is_dark;
        let search_open = Modals::global(cx).read(cx).search_open;
        let fullscreen = self.playing.fullscreen;
        let covered = self.layers.drawer.read(cx).inset();

        let close_search = |_: &gpui::MouseDownEvent, _: &mut Window, cx: &mut gpui::App| {
            Modals::global(cx).update(cx, |modals, cx| {
                if modals.search_open {
                    modals.close_search(cx);
                }
            });
        };

        let page_bg = if artwork_active {
            if is_dark {
                theme::black(0.24)
            } else {
                theme::white(0.45)
            }
        } else {
            colors.bg_primary
        };
        let page = div()
            .absolute()
            .top_0()
            .bottom_0()
            .left_0()
            .w(width - covered)
            .overflow_hidden()
            .rounded(layout::PAGE_RADIUS)
            .bg(page_bg)
            // the queue does not squeeze the page: it keeps its width and is clipped
            .child(
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left_0()
                    .w(width)
                    .child(
                        div()
                            .absolute()
                            .inset_0()
                            .child(self.layers.backdrop.clone()),
                    )
                    .child(div().relative().size_full().child(self.outlet.clone())),
            )
            .child(corner(false, false, colors.bg_canvas, backdrop_sample.clone()))
            .child(corner(true, false, colors.bg_canvas, backdrop_sample.clone()))
            .child(corner(false, true, colors.bg_canvas, backdrop_sample.clone()))
            .child(corner(true, true, colors.bg_canvas, backdrop_sample))
            .when(artwork_active, |page| {
                page.child(
                    div()
                        .absolute()
                        .inset_0()
                        .rounded(layout::PAGE_RADIUS)
                        .border_1()
                        .border_color(if is_dark {
                            theme::white(0.06)
                        } else {
                            theme::black(0.06)
                        }),
                )
            });

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .h_full()
            .gap(px(4.))
            .when(!fullscreen, |column| {
                column.child(
                    div()
                        .flex_none()
                        .capture_any_mouse_down(close_search)
                        .child(self.header.clone()),
                )
            })
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(page)
                    // the page is guarded while search is open
                    .when(search_open, |area| {
                        area.child(
                            div()
                                .id("search-guard")
                                .absolute()
                                .inset_0()
                                .occlude()
                                .on_mouse_down(MouseButton::Left, close_search),
                        )
                    })
                    // it places itself at the right edge and closes itself
                    .child(self.layers.drawer.clone()),
            )
            .when(self.playing.mini_player, |column| {
                column.child(
                    div()
                        .flex_none()
                        .relative()
                        .w_full()
                        .capture_any_mouse_down(close_search)
                        .child(self.layers.mini_player.clone()),
                )
            })
    }
}

impl Render for AppFrame {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.colors().clone();
        let viewport = window.viewport_size();
        let edge_to_edge = window.is_maximized() || window.is_fullscreen();
        let outer_radius = if edge_to_edge {
            px(0.)
        } else {
            radius::ITEM
        };
        let login = *Router::global(cx).read(cx).current() == Route::Login;
        let is_dark = cx.theme().is_dark;
        let fullscreen = self.playing.fullscreen;
        let artwork_active = !login && has_artwork_background(cx);
        // Dark scrim is 0.70 (2x darker than fullscreen's 0.40 scrim).
        let scrim = if is_dark {
            theme::black(0.70)
        } else {
            theme::white(0.74)
        };
        let (artwork_layer, backdrop_sample) = if artwork_active {
            let url = Player::global(cx)
                .read(cx)
                .current_track()
                .map(|track| track.cover_url().to_owned())
                .unwrap_or_default();
            let animate = self.playing.is_playing && !fullscreen;
            let layer = self.artwork_backdrop.element(
                &url,
                animate,
                outer_radius,
                |this| &mut this.artwork_backdrop,
                window,
                cx,
            );
            let sample = self.artwork_backdrop.sample(colors.bg_canvas, scrim);
            (Some(layer), Some(sample))
        } else {
            self.artwork_backdrop.stop(window);
            (None, None)
        };
        let slide = self.fullscreen.advance(fullscreen, window);
        // The fullscreen player covers the window, so the native titlebar must not sit above it.
        // While it slides away, bring the titlebar back as soon as the overlay's top edge clears
        // the traffic-light strip, instead of waiting for the whole slide to finish.
        #[cfg(target_os = "macos")]
        {
            let overlay_top = viewport.height * (1. - slide);
            let covered = fullscreen
                || (slide > 0. && overlay_top < layout::MAC_TITLEBAR_CLEARANCE);
            let hidden = !login && covered;
            if hidden != self.native_titlebar_hidden {
                window.set_native_titlebar_visibility(!hidden);
                self.native_titlebar_hidden = hidden;
            }
        }

        let root = div()
            .id("app-frame")
            .track_focus(&self.focus)
            .capture_key_down(|event, _, _| crate::features::shortcuts::note_key_down(event))
            .capture_any_mouse_down(|event, _, _| crate::ui::dismiss_tooltip(event.position))
            .on_drag_move::<ExternalPaths>(wake_hover)
            .relative()
            .size_full()
            .overflow_hidden()
            .when(!edge_to_edge, |root| root.rounded(radius::ITEM))
            .bg(if fullscreen {
                theme::black(1.)
            } else {
                colors.bg_canvas
            });

        let root = if login {
            let controls = if uses_native_controls(window) {
                None
            } else {
                Some(window_controls_capsule(window, cx))
            };
            root.child(div().size_full().child(self.outlet.clone()))
                .child(
                    drag_area("login-drag", window, cx)
                        .absolute()
                        .top_0()
                        .left_0()
                        .right_0()
                        .h(px(32.)),
                )
                .children(controls.map(|c| div().absolute().top(px(GAP)).right(px(GAP)).child(c)))
                .children(self.layers.overlays.iter().cloned())
        } else {
            // window minus both paddings, the sidebar and the gap after it
            let width = viewport.width - px(3. * GAP) - layout::SIDEBAR;
            let strip_top = drag_area("window-top", window, cx)
                .absolute()
                .top_0()
                .left_0()
                .right_0()
                .h(px(GAP));
            let strip_logo = drag_area("window-logo", window, cx)
                .absolute()
                .top_0()
                .left_0()
                .w(px(2. * GAP) + layout::SIDEBAR)
                .h(layout::SIDEBAR_DRAG);
            let row = div()
                .flex()
                .size_full()
                .gap(px(GAP))
                .p(px(GAP))
                .child(
                    div()
                        .relative()
                        .flex_none()
                        .w(layout::SIDEBAR)
                        .h_full()
                        .child(self.sidebar.clone()),
                )
                .child(self.main_column(width, artwork_active, backdrop_sample, cx));
            root.when_some(artwork_layer, |root, layer| {
                root.child(
                    div()
                        .absolute()
                        .inset_0()
                        .child(layer)
                        .child(
                            div()
                                .absolute()
                                .inset_0()
                                .when(!edge_to_edge, |d| d.rounded(outer_radius))
                                .bg(scrim),
                        ),
                )
            })
            .child(row)
                .child(strip_top)
                .child(strip_logo)
                .when(slide > 0., |root| {
                    root.child(
                        div()
                            .absolute()
                            .left_0()
                            .right_0()
                            .top(viewport.height * (1. - slide))
                            .h(viewport.height)
                            .overflow_hidden()
                            .when(!edge_to_edge, |d| d.rounded(radius::ITEM))
                            .bg(theme::black(1.))
                            .occlude()
                            .child(self.layers.fullscreen.clone()),
                    )
                })
                .children(self.layers.overlays.iter().cloned())
                .when(fullscreen && !uses_native_controls(window), |root| {
                    root.child(
                        div()
                            .absolute()
                            .top(px(GAP))
                            .right(px(GAP))
                            .child(window_controls_notch(window, cx)),
                    )
                })
        };

        div().size_full().child(root).with_animation(
            "app-shell-enter",
            Animation::new(Duration::from_millis(200)),
            |shell, t| shell.opacity(t),
        )
    }
}
