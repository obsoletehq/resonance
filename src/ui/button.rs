use std::{f32::consts::TAU, rc::Rc, sync::Arc, time::Duration};

use gpui::{
    Animation, AnimationExt, AnyElement, App, ClickEvent, Div, ElementId, FocusHandle, Hsla,
    IntoElement, LineCap, LineJoin, MouseButton, PathBuilder, PathStyle, Pixels, Point, Refineable,
    RenderOnce, SharedString, StrokeOptions, StyleRefinement, Window, canvas, div,
    linear_color_stop, linear_gradient, point, prelude::*, px, svg,
};

use crate::theme::{self, ActiveTheme, radius};

pub type ClickHandler = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

pub(crate) fn control_focus(id: &ElementId, window: &mut Window, cx: &mut App) -> FocusHandle {
    let key = ElementId::NamedChild(Arc::new(id.clone()), "focus".into());
    window
        .use_keyed_state(key, cx, |_, cx| cx.focus_handle())
        .read(cx)
        .clone()
        .tab_index(0)
        .tab_stop(true)
}

pub(crate) fn focus_ring(
    handle: &FocusHandle,
    window: &Window,
    corner: Pixels,
    color: Hsla,
) -> Option<Div> {
    (handle.is_focused(window) && window.last_input_was_keyboard()).then(|| {
        div()
            .absolute()
            .top(px(-3.))
            .left(px(-3.))
            .right(px(-3.))
            .bottom(px(-3.))
            .border_2()
            .border_color(color)
            .rounded(corner + px(3.))
    })
}

pub(crate) fn stroke_glyph(
    size: Pixels,
    viewbox: f32,
    width: f32,
    color: Hsla,
    draw: impl Fn(&mut PathBuilder, &dyn Fn(f32, f32) -> Point<Pixels>) + 'static,
) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let scale = f32::from(size) / viewbox;
            let origin = bounds.origin;
            let map = move |x: f32, y: f32| origin + point(px(x * scale), px(y * scale));
            let style = StrokeOptions {
                line_width: width * scale,
                line_cap: LineCap::Round,
                line_join: LineJoin::Round,
                ..Default::default()
            };
            let mut builder =
                PathBuilder::stroke(px(width * scale)).with_style(PathStyle::Stroke(style));
            draw(&mut builder, &map);
            if let Ok(path) = builder.build() {
                window.paint_path(path, color);
            }
        },
    )
    .size(size)
    .flex_shrink_0()
}

pub(crate) fn arc(
    builder: &mut PathBuilder,
    map: &dyn Fn(f32, f32) -> Point<Pixels>,
    center: f32,
    r: f32,
    from: f32,
    to: f32,
) {
    let steps = ((to - from).abs() * 48.).ceil().max(1.) as usize;
    for step in 0..=steps {
        let angle = (from + (to - from) * step as f32 / steps as f32) * TAU;
        let at = map(center + r * angle.sin(), center - r * angle.cos());
        if step == 0 {
            builder.move_to(at);
        } else {
            builder.line_to(at);
        }
    }
}

pub(crate) fn ring_spinner(
    id: impl Into<ElementId>,
    size: Pixels,
    color: Hsla,
) -> impl IntoElement {
    div().size(size).flex_shrink_0().with_animation(
        id,
        Animation::new(Duration::from_secs(1)).repeat(),
        move |this, turn| {
            this.child(stroke_glyph(
                size,
                f32::from(size),
                2.,
                color,
                move |builder, map| {
                    let half = f32::from(size) / 2.;
                    arc(builder, map, half, half - 1., turn + 0.125, turn + 0.875);
                },
            ))
        },
    )
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ButtonVariant {
    #[default]
    Primary,
    Ghost,
    Secondary,
    Outline,
    Glass,
    GlassPrimary,
    GlassAction,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ButtonSize {
    #[default]
    Default,
    Sm,
    Lg,
    Icon,
}

struct Look {
    bg: Option<Hsla>,
    hover_bg: Option<Hsla>,
    text: Hsla,
    hover_text: Hsla,
    border: Option<Hsla>,
    hover_opacity: Option<f32>,
    gradient: Option<(f32, f32)>,
    hover_gradient: Option<(f32, f32)>,
}

impl ButtonVariant {
    fn look(self, cx: &App) -> Look {
        let colors = cx.colors();
        let base = Look {
            bg: None,
            hover_bg: None,
            text: colors.text_primary,
            hover_text: colors.text_primary,
            border: None,
            hover_opacity: None,
            gradient: None,
            hover_gradient: None,
        };
        match self {
            Self::Primary => Look {
                bg: Some(colors.btn_primary_bg),
                text: colors.btn_primary_text,
                hover_text: colors.btn_primary_text,
                hover_opacity: Some(0.9),
                ..base
            },
            Self::Secondary => Look {
                bg: Some(colors.border_alpha_14),
                hover_bg: Some(colors.border_alpha_33),
                ..base
            },
            Self::Outline => Look {
                border: Some(colors.border_alpha_14),
                hover_bg: Some(colors.border_alpha_14),
                ..base
            },
            Self::Ghost => Look {
                text: colors.text_secondary,
                hover_bg: Some(colors.border_alpha_14),
                ..base
            },
            Self::Glass | Self::GlassAction => Look {
                text: theme::white(1.),
                hover_text: theme::white(1.),
                gradient: Some((0.52, 0.42)),
                hover_gradient: Some((0.66, 0.56)),
                ..base
            },
            Self::GlassPrimary => Look {
                bg: Some(theme::white(1.)),
                hover_bg: Some(gpui::rgb(0xf0f0f2).into()),
                text: theme::black(1.),
                hover_text: theme::black(1.),
                ..base
            },
        }
    }
}

fn glass(alpha: (f32, f32)) -> gpui::Background {
    linear_gradient(
        135.,
        linear_color_stop(theme::black(alpha.0), 0.),
        linear_color_stop(theme::black(alpha.1), 1.),
    )
}

#[derive(IntoElement)]
pub struct Button {
    id: ElementId,
    variant: ButtonVariant,
    size: ButtonSize,
    style: StyleRefinement,
    icon: Option<SharedString>,
    trailing_icon: Option<SharedString>,
    icon_size: Pixels,
    icon_color: Option<Hsla>,
    hover_bg: Option<Hsla>,
    hover_text: Option<Hsla>,
    disabled: bool,
    tooltip: Option<SharedString>,
    on_click: Option<ClickHandler>,
    children: Vec<AnyElement>,
}

impl Button {
    pub fn new(id: impl Into<ElementId>) -> Self {
        Self {
            id: id.into(),
            variant: ButtonVariant::default(),
            size: ButtonSize::default(),
            style: StyleRefinement::default(),
            icon: None,
            trailing_icon: None,
            icon_size: px(16.),
            icon_color: None,
            hover_bg: None,
            hover_text: None,
            disabled: false,
            tooltip: None,
            on_click: None,
            children: Vec::new(),
        }
    }

    pub fn id(mut self, id: impl Into<ElementId>) -> Self {
        self.id = id.into();
        self
    }

    pub fn variant(mut self, variant: ButtonVariant) -> Self {
        self.variant = variant;
        self
    }

    pub fn ghost(self) -> Self {
        self.variant(ButtonVariant::Ghost)
    }

    pub fn secondary(self) -> Self {
        self.variant(ButtonVariant::Secondary)
    }

    pub fn outline(self) -> Self {
        self.variant(ButtonVariant::Outline)
    }

    pub fn button_size(mut self, size: ButtonSize) -> Self {
        self.size = size;
        self
    }

    pub fn sm(self) -> Self {
        self.button_size(ButtonSize::Sm)
    }

    pub fn lg(self) -> Self {
        self.button_size(ButtonSize::Lg)
    }

    pub fn label(mut self, label: impl Into<SharedString>) -> Self {
        self.children.push(label.into().into_any_element());
        self
    }

    pub fn icon(mut self, path: impl Into<SharedString>) -> Self {
        self.icon = Some(path.into());
        self
    }

    pub fn trailing_icon(mut self, path: impl Into<SharedString>) -> Self {
        self.trailing_icon = Some(path.into());
        self
    }

    pub fn icon_size(mut self, size: Pixels) -> Self {
        self.icon_size = size;
        self
    }

    pub fn icon_color(mut self, color: Hsla) -> Self {
        self.icon_color = Some(color);
        self
    }

    pub fn hover_bg(mut self, color: Hsla) -> Self {
        self.hover_bg = Some(color);
        self
    }

    pub fn hover_text_color(mut self, color: Hsla) -> Self {
        self.hover_text = Some(color);
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    pub fn tooltip(mut self, text: impl Into<SharedString>) -> Self {
        self.tooltip = Some(text.into());
        self
    }

    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Rc::new(handler));
        self
    }
}

impl Styled for Button {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

impl ParentElement for Button {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.children.extend(elements);
    }
}

impl RenderOnce for Button {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let look = self.variant.look(cx);
        let ring = cx.colors().text_primary.opacity(0.7);
        let focus = control_focus(&self.id, window, cx);
        let text = self.style.text.color.unwrap_or(look.text);
        let custom_text = self.style.text.color;
        let hover_text = self.hover_text.or(custom_text).unwrap_or(look.hover_text);
        let hover_bg = self.hover_bg.or(look.hover_bg);
        let hover_gradient = look.hover_gradient.filter(|_| self.hover_bg.is_none());
        let corner = self
            .style
            .corner_radii
            .top_left
            .map_or(radius::CONTROL, |r| r.to_pixels(window.rem_size()));
        let group: SharedString = "button".into();

        let icon_slot = |path: SharedString| {
            let icon = svg()
                .path(path)
                .size(self.icon_size)
                .flex_shrink_0()
                .text_color(self.icon_color.unwrap_or(text));
            if self.disabled || self.icon_color.is_some() {
                icon
            } else {
                icon.group_hover(group.clone(), move |s| s.text_color(hover_text))
            }
        };
        let leading = self.icon.clone().map(icon_slot);
        let trailing = self.trailing_icon.clone().map(icon_slot);

        let mut button = div()
            .id(self.id.clone())
            .group(group.clone())
            .relative()
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .gap(px(8.))
            .rounded(radius::CONTROL)
            .border_1()
            .border_color(look.border.unwrap_or(gpui::transparent_black()))
            .text_size(px(13.5))
            .line_height(px(16.))
            .whitespace_nowrap()
            .text_color(look.text);
        button = match self.size {
            ButtonSize::Default => button.h(px(44.)).px(px(18.)).py(px(8.)),
            ButtonSize::Sm => button.h(px(36.)).px(px(14.)).text_size(theme::text::BODY),
            ButtonSize::Lg => button.h(px(52.)).px(px(24.)).text_size(theme::text::TITLE),
            ButtonSize::Icon => button.size(px(44.)),
        };
        if let Some(bg) = look.bg {
            button = button.bg(bg);
        }
        if let Some(alpha) = look.gradient {
            button = button.bg(glass(alpha));
        }
        button.style().refine(&self.style);

        if self.disabled {
            button = button.opacity(0.5);
        } else {
            let hover_opacity = look.hover_opacity;
            button = button
                .cursor_pointer()
                .track_focus(&focus)
                // a pointer press must not take the focus away from a text field
                .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
                .hover(move |mut s| {
                    s = s.text_color(hover_text);
                    if let Some(bg) = hover_bg {
                        s = s.bg(bg);
                    }
                    if let Some(alpha) = hover_gradient {
                        s = s.bg(glass(alpha));
                    }
                    if let Some(opacity) = hover_opacity {
                        s = s.opacity(opacity);
                    }
                    s
                });
            if let Some(on_click) = self.on_click {
                button = button.on_click(move |event, window, cx| on_click(event, window, cx));
            }
        }
        if let Some(tooltip) = self.tooltip {
            button = button
                .tooltip(super::tooltip(tooltip))
                .tooltip_show_delay(super::TOOLTIP_DELAY);
        }

        button
            .children(leading)
            .children(self.children)
            .children(trailing)
            .children(focus_ring(&focus, window, corner, ring))
    }
}

#[derive(IntoElement)]
pub struct IconButton {
    id: ElementId,
    icon: SharedString,
    box_size: Pixels,
    icon_size: Pixels,
    color: Option<Hsla>,
    hover_color: Option<Hsla>,
    hover_bg: Option<Hsla>,
    style: StyleRefinement,
    disabled: bool,
    tooltip: Option<SharedString>,
    on_click: Option<ClickHandler>,
}

impl IconButton {
    pub fn new(id: impl Into<ElementId>, icon: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            icon: icon.into(),
            box_size: px(32.),
            icon_size: px(16.),
            color: None,
            hover_color: None,
            hover_bg: None,
            style: StyleRefinement::default(),
            disabled: false,
            tooltip: None,
            on_click: None,
        }
    }

    pub fn id(mut self, id: impl Into<ElementId>) -> Self {
        self.id = id.into();
        self
    }

    pub fn box_size(mut self, size: Pixels) -> Self {
        self.box_size = size;
        self
    }

    pub fn icon_size(mut self, size: Pixels) -> Self {
        self.icon_size = size;
        self
    }

    pub fn color(mut self, color: Hsla) -> Self {
        self.color = Some(color);
        self
    }

    pub fn hover_color(mut self, color: Hsla) -> Self {
        self.hover_color = Some(color);
        self
    }

    pub fn hover_bg(mut self, color: Hsla) -> Self {
        self.hover_bg = Some(color);
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    pub fn tooltip(mut self, text: impl Into<SharedString>) -> Self {
        self.tooltip = Some(text.into());
        self
    }

    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Rc::new(handler));
        self
    }
}

impl Styled for IconButton {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

impl RenderOnce for IconButton {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.colors();
        let color = self.color.unwrap_or(colors.text_secondary);
        let hover_color = self.hover_color.unwrap_or(colors.text_primary);
        let hover_bg = self.hover_bg.unwrap_or(colors.fill);
        let ring = colors.text_primary.opacity(0.7);
        let focus = control_focus(&self.id, window, cx);
        let corner = self
            .style
            .corner_radii
            .top_left
            .map_or(radius::CONTROL, |r| r.to_pixels(window.rem_size()));
        let group: SharedString = "icon-button".into();

        let mut icon = svg()
            .path(self.icon)
            .size(self.icon_size)
            .flex_shrink_0()
            .text_color(color);
        let mut button = div()
            .id(self.id)
            .group(group.clone())
            .relative()
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .size(self.box_size)
            .rounded(radius::CONTROL);
        button.style().refine(&self.style);

        if self.disabled {
            button = button.opacity(0.5);
        } else {
            icon = icon.group_hover(group, move |s| s.text_color(hover_color));
            button = button
                .cursor_pointer()
                .track_focus(&focus)
                .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
                .hover(move |s| s.bg(hover_bg));
            if let Some(on_click) = self.on_click {
                button = button.on_click(move |event, window, cx| on_click(event, window, cx));
            }
        }
        if let Some(tooltip) = self.tooltip {
            button = button
                .tooltip(super::tooltip(tooltip))
                .tooltip_show_delay(super::TOOLTIP_DELAY);
        }

        button
            .child(icon)
            .children(focus_ring(&focus, window, corner, ring))
    }
}
