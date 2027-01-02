//! `useScrollFade`: a scroller fades out at the edges that have more content.

use gpui::{
    Div, Hsla, IntoElement, Pixels, ScrollHandle, canvas, div, linear_color_stop, linear_gradient,
    prelude::*, px,
};

const EDGE_TOLERANCE: f32 = 4.;
const FADE_SIZE: f32 = 28.;

fn edges_from(scrolled: f32, max: f32) -> (bool, bool) {
    if max <= EDGE_TOLERANCE {
        return (false, false);
    }
    let scrolled = scrolled.clamp(0., max);
    (scrolled > EDGE_TOLERANCE, scrolled < max - EDGE_TOLERANCE)
}

fn edges(handle: &ScrollHandle) -> (bool, bool) {
    edges_from(
        -f32::from(handle.offset().y),
        f32::from(handle.max_offset().y),
    )
}

/// Lays the fades over `scroller`, which must track `handle` and sit on `background`.
/// `corners` rounds the bottom fade like the box it lies in: left and right.
pub fn faded(
    scroller: impl IntoElement,
    handle: &ScrollHandle,
    background: Hsla,
    corners: (Pixels, Pixels),
) -> Div {
    let (top, bottom) = edges(handle);
    let gradient = |angle: f32| {
        linear_gradient(
            angle,
            linear_color_stop(background, 0.),
            linear_color_stop(background.opacity(0.), 1.),
        )
    };
    let fade = || div().absolute().left_0().right_0().h(px(FADE_SIZE));
    let watched = handle.clone();
    div()
        .relative()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .child(scroller)
        .children(top.then(|| fade().top_0().bg(gradient(180.))))
        .children(bottom.then(|| {
            fade()
                .bottom_0()
                .rounded_bl(corners.0)
                .rounded_br(corners.1)
                .bg(gradient(0.))
        }))
        // the handle is measured while the scroller lays out, so look again afterwards
        .child(
            canvas(
                move |_, window, _| {
                    if edges(&watched) != (top, bottom) {
                        window.request_animation_frame();
                    }
                },
                |_, _, _, _| {},
            )
            .absolute()
            .size_0(),
        )
}

#[cfg(test)]
mod tests {
    use super::edges_from;

    #[test]
    fn non_scrollable_page_never_shows_top_or_bottom_fade() {
        assert_eq!(edges_from(0., 0.), (false, false));
        assert_eq!(edges_from(24., 0.), (false, false));
        assert_eq!(edges_from(-12., 0.), (false, false));
        assert_eq!(edges_from(10., 4.), (false, false));
    }

    #[test]
    fn scrollable_page_shows_fades_only_where_more_content_exists() {
        assert_eq!(edges_from(0., 200.), (false, true));
        assert_eq!(edges_from(50., 200.), (true, true));
        assert_eq!(edges_from(200., 200.), (true, false));
        assert_eq!(edges_from(240., 200.), (true, false));
    }
}
