use std::{rc::Rc, sync::Arc};

use gpui::{
    AnyElement, App, ClickEvent, ElementId, FontWeight, IntoElement, Refineable, RenderOnce,
    SharedString, StyleRefinement, Window, div, prelude::*, px, svg,
};

use super::{Button, ButtonVariant, ClickHandler, ring_spinner};
use crate::theme::{self, ActiveTheme, radius};

#[derive(IntoElement)]
pub struct DialogHeader {
    title: SharedString,
    description: Option<SharedString>,
    trailing: Option<AnyElement>,
    style: StyleRefinement,
}

impl DialogHeader {
    pub fn new(title: impl Into<SharedString>) -> Self {
        Self {
            title: title.into(),
            description: None,
            trailing: None,
            style: StyleRefinement::default(),
        }
    }

    pub fn description(mut self, description: impl Into<SharedString>) -> Self {
        self.description = Some(description.into());
        self
    }

    pub fn trailing(mut self, trailing: impl IntoElement) -> Self {
        self.trailing = Some(trailing.into_any_element());
        self
    }
}

impl Styled for DialogHeader {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

impl RenderOnce for DialogHeader {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.colors();
        let mut header = div()
            .flex()
            .items_start()
            .justify_between()
            .gap(px(12.))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap(px(4.))
                    .child(
                        div()
                            .text_size(theme::text::HEADING)
                            .font_weight(FontWeight::SEMIBOLD)
                            .line_height(px(21.6))
                            .text_color(colors.text_primary)
                            .child(self.title),
                    )
                    .children(self.description.map(|description| {
                        div()
                            .text_size(theme::text::BODY)
                            .line_height(px(18.85))
                            .text_color(colors.text_tertiary)
                            .child(description)
                    })),
            )
            .children(
                self.trailing
                    .map(|trailing| div().flex_shrink_0().child(trailing)),
            );
        header.style().refine(&self.style);
        header
    }
}

#[derive(IntoElement)]
pub struct DialogActions {
    style: StyleRefinement,
    children: Vec<AnyElement>,
}

impl DialogActions {
    pub fn new() -> Self {
        Self {
            style: StyleRefinement::default(),
            children: Vec::new(),
        }
    }
}

impl Default for DialogActions {
    fn default() -> Self {
        Self::new()
    }
}

impl Styled for DialogActions {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

impl ParentElement for DialogActions {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.children.extend(elements);
    }
}

impl RenderOnce for DialogActions {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let mut row = div().flex().flex_wrap().gap(px(8.)).w_full();
        row.style().refine(&self.style);
        row.children(self.children)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DialogButtonVariant {
    Primary,
    #[default]
    Secondary,
    Danger,
}

#[derive(IntoElement)]
pub struct DialogButton {
    id: ElementId,
    variant: DialogButtonVariant,
    loading: bool,
    disabled: bool,
    icon: Option<SharedString>,
    style: StyleRefinement,
    on_click: Option<ClickHandler>,
    children: Vec<AnyElement>,
}

impl DialogButton {
    pub fn new(id: impl Into<ElementId>) -> Self {
        Self {
            id: id.into(),
            variant: DialogButtonVariant::default(),
            loading: false,
            disabled: false,
            icon: None,
            style: StyleRefinement::default(),
            on_click: None,
            children: Vec::new(),
        }
    }

    pub fn id(mut self, id: impl Into<ElementId>) -> Self {
        self.id = id.into();
        self
    }

    pub fn variant(mut self, variant: DialogButtonVariant) -> Self {
        self.variant = variant;
        self
    }

    pub fn primary(self) -> Self {
        self.variant(DialogButtonVariant::Primary)
    }

    pub fn danger(self) -> Self {
        self.variant(DialogButtonVariant::Danger)
    }

    pub fn loading(mut self, loading: bool) -> Self {
        self.loading = loading;
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    pub fn label(mut self, label: impl Into<SharedString>) -> Self {
        self.children.push(label.into().into_any_element());
        self
    }

    pub fn icon(mut self, path: impl Into<SharedString>) -> Self {
        self.icon = Some(path.into());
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

impl Styled for DialogButton {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

impl ParentElement for DialogButton {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.children.extend(elements);
    }
}

impl RenderOnce for DialogButton {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.colors();
        let (variant, text) = match self.variant {
            DialogButtonVariant::Primary => (ButtonVariant::Primary, colors.btn_primary_text),
            DialogButtonVariant::Secondary => (ButtonVariant::Secondary, colors.text_primary),
            DialogButtonVariant::Danger => (ButtonVariant::Secondary, theme::white(1.)),
        };
        let mut button = Button::new(self.id.clone())
            .variant(variant)
            .disabled(self.disabled || self.loading)
            .flex_1()
            .h(px(44.))
            .rounded(radius::ITEM)
            .border_0()
            .px(px(16.))
            .text_size(theme::text::LABEL)
            .font_weight(FontWeight::MEDIUM);
        match self.variant {
            DialogButtonVariant::Primary => {}
            DialogButtonVariant::Secondary => {
                button = button
                    .bg(colors.fill)
                    .hover_bg(colors.fill_hover)
                    .text_color(colors.text_primary);
            }
            DialogButtonVariant::Danger => {
                let red = colors.accent_secondary;
                button = button
                    .bg(red)
                    .hover_bg(red.opacity(0.9))
                    .text_color(theme::white(1.));
            }
        }
        button.style().refine(&self.style);
        if let Some(on_click) = self.on_click {
            button = button.on_click(move |event, window, cx| on_click(event, window, cx));
        }

        button
            .when(self.loading, |button| {
                button.child(div().opacity(0.7).child(ring_spinner(
                    ElementId::NamedChild(Arc::new(self.id.clone()), "spinner".into()),
                    px(14.),
                    text,
                )))
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(6.))
                    .py(px(2.))
                    .children(self.icon.map(|path| {
                        svg()
                            .path(path)
                            .size(px(16.))
                            .flex_shrink_0()
                            .text_color(text)
                    }))
                    .children(self.children),
            )
    }
}
