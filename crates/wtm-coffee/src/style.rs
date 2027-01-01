//! What an element looks like, and the chained methods that say so.
//!
//! Every field is optional: unset means "not said", so one style can be laid
//! over another (`hover`, `focus`) and text styles can pass to children.

use crate::geometry::{Background, Hsla, Length, Pixels};
use crate::SharedString;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Align {
    Center,
    End,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Justify {
    Center,
    End,
    Between,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Overflow {
    Hidden,
    Scroll,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorStyle {
    Arrow,
    IBeam,
    PointingHand,
    ResizeUpDown,
    ResizeLeftRight,
    ResizeUpLeftDownRight,
    ResizeUpRightDownLeft,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FontWeight(pub f32);

impl FontWeight {
    pub const NORMAL: FontWeight = FontWeight(400.0);
    pub const MEDIUM: FontWeight = FontWeight(500.0);
    pub const SEMIBOLD: FontWeight = FontWeight(600.0);
    pub const BOLD: FontWeight = FontWeight(700.0);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FontFallbacks;

impl FontFallbacks {
    /// Coffee picks its own fallback when a family is missing.
    pub fn from_fonts(_fonts: Vec<String>) -> Self {
        FontFallbacks
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Font {
    pub family: SharedString,
    pub fallbacks: Option<FontFallbacks>,
}

pub fn font(family: impl Into<SharedString>) -> Font {
    Font {
        family: family.into(),
        fallbacks: None,
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct BoxShadow {
    pub color: Hsla,
    pub offset: crate::Point<Pixels>,
    pub blur_radius: Pixels,
    pub spread_radius: Pixels,
    pub inset: bool,
}

macro_rules! style {
    ($($(#[$doc:meta])* $field:ident: $type:ty),* $(,)?) => {
        #[derive(Clone, Debug, Default, PartialEq)]
        pub struct Style {
            $($(#[$doc])* pub $field: Option<$type>,)*
        }

        impl Style {
            /// Lay `over` on top: what it says wins.
            pub(crate) fn refine(&mut self, over: &Style) {
                $(if over.$field.is_some() {
                    self.$field.clone_from(&over.$field);
                })*
            }
        }
    };
}

/// The style a `hover` or `focus` closure fills in.
pub type StyleRefinement = Style;

style! {
    /// Children flow as a flex line. Without it they stack like CSS blocks.
    flex: bool,
    column: bool,
    wrap: bool,
    items: Align,
    justify: Justify,
    gap: f32,
    grow: f32,
    shrink: f32,
    width: Length,
    height: Length,
    min_width: Length,
    min_height: Length,
    max_width: Length,
    max_height: Length,
    pad_top: f32,
    pad_right: f32,
    pad_bottom: f32,
    pad_left: f32,
    margin_top: f32,
    margin_bottom: f32,
    absolute: bool,
    top: f32,
    right: f32,
    bottom: f32,
    left: f32,
    overflow_x: Overflow,
    overflow_y: Overflow,
    /// Accepted for GPUI's sake. Coffee never lets a vertical scroll move a
    /// horizontal scroller.
    restrict_scroll_to_axis: bool,
    background: Background,
    border_top: f32,
    border_right: f32,
    border_bottom: f32,
    border_left: f32,
    border_color: Hsla,
    round_top_left: f32,
    round_top_right: f32,
    round_bottom_right: f32,
    round_bottom_left: f32,
    shadow: Vec<BoxShadow>,
    opacity: f32,
    cursor: CursorStyle,
    // The rest passes to children.
    text_color: Hsla,
    text_size: f32,
    line_height: f32,
    font_family: SharedString,
    font_weight: FontWeight,
    text_right: bool,
    nowrap: bool,
    truncate: bool,
}

/// Text style with everything known, as it reaches one piece of text.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TextStyle {
    pub color: Hsla,
    pub size: f32,
    line_height: Option<f32>,
    pub family: Option<SharedString>,
    pub weight: f32,
    pub right: bool,
    pub nowrap: bool,
    pub truncate: bool,
}

impl Default for TextStyle {
    fn default() -> Self {
        TextStyle {
            color: crate::hsla(0.0, 0.0, 0.0, 1.0),
            size: 16.0,
            line_height: None,
            family: None,
            weight: FontWeight::NORMAL.0,
            right: false,
            nowrap: false,
            truncate: false,
        }
    }
}

impl TextStyle {
    pub fn inherit(&self, style: &Style) -> TextStyle {
        TextStyle {
            color: style.text_color.unwrap_or(self.color),
            size: style.text_size.unwrap_or(self.size),
            line_height: style.line_height.or(self.line_height),
            family: style.font_family.clone().or_else(|| self.family.clone()),
            weight: style.font_weight.map_or(self.weight, |w| w.0),
            right: style.text_right.unwrap_or(self.right),
            nowrap: style.nowrap.unwrap_or(self.nowrap),
            truncate: style.truncate.unwrap_or(self.truncate),
        }
    }

    /// The height of a line in points. Unless it is set, it is the golden
    /// ratio times the size, rounded, as in GPUI.
    pub fn line_height(&self) -> f32 {
        self.line_height
            .unwrap_or(self.size * std::f32::consts::GOLDEN_RATIO)
            .round()
    }
}

macro_rules! set {
    ($($(#[$doc:meta])* $name:ident($($arg:ident: $type:ty)?) => |$style:ident| $body:expr;)*) => {
        $($(#[$doc])*
        fn $name(mut self $(, $arg: $type)?) -> Self {
            let $style = self.style();
            $body;
            self
        })*
    };
}

macro_rules! borders {
    ($($name:ident, $one:ident, [$($field:ident),*];)*) => {
        $(fn $name(mut self, width: Pixels) -> Self {
            let style = self.style();
            $(style.$field = Some(width.0);)*
            self
        }
        fn $one(self) -> Self {
            self.$name(Pixels(1.0))
        })*
    };
}

pub trait Styled: Sized {
    fn style(&mut self) -> &mut StyleRefinement;

    set! {
        flex() => |s| s.flex = Some(true);
        flex_col() => |s| s.column = Some(true);
        flex_wrap() => |s| s.wrap = Some(true);
        flex_1() => |s| { s.grow = Some(1.0); s.shrink = Some(1.0) };
        flex_none() => |s| { s.grow = Some(0.0); s.shrink = Some(0.0) };
        flex_grow() => |s| s.grow = Some(1.0);
        flex_shrink_0() => |s| s.shrink = Some(0.0);
        items_center() => |s| s.items = Some(Align::Center);
        items_end() => |s| s.items = Some(Align::End);
        /// Coffee has no baseline alignment. The bottom edge is within a point
        /// of it for the text sizes the app puts on one line.
        items_baseline() => |s| s.items = Some(Align::End);
        justify_center() => |s| s.justify = Some(Justify::Center);
        justify_end() => |s| s.justify = Some(Justify::End);
        justify_between() => |s| s.justify = Some(Justify::Between);
        gap(gap: Pixels) => |s| s.gap = Some(gap.0);
        w(width: impl Into<Length>) => |s| s.width = Some(width.into());
        h(height: impl Into<Length>) => |s| s.height = Some(height.into());
        size(size: impl Into<Length>) => |s| {
            let size = size.into();
            s.width = Some(size);
            s.height = Some(size);
        };
        w_full() => |s| s.width = Some(Length::Fraction(1.0));
        h_full() => |s| s.height = Some(Length::Fraction(1.0));
        size_full() => |s| {
            s.width = Some(Length::Fraction(1.0));
            s.height = Some(Length::Fraction(1.0));
        };
        size_0() => |s| {
            s.width = Some(Length::Px(0.0));
            s.height = Some(Length::Px(0.0));
        };
        min_w(width: impl Into<Length>) => |s| s.min_width = Some(width.into());
        min_h(height: impl Into<Length>) => |s| s.min_height = Some(height.into());
        max_w(width: impl Into<Length>) => |s| s.max_width = Some(width.into());
        max_h(height: impl Into<Length>) => |s| s.max_height = Some(height.into());
        min_w_0() => |s| s.min_width = Some(Length::Px(0.0));
        min_h_0() => |s| s.min_height = Some(Length::Px(0.0));
        pt(pad: Pixels) => |s| s.pad_top = Some(pad.0);
        pr(pad: Pixels) => |s| s.pad_right = Some(pad.0);
        pb(pad: Pixels) => |s| s.pad_bottom = Some(pad.0);
        pl(pad: Pixels) => |s| s.pad_left = Some(pad.0);
        px(pad: Pixels) => |s| { s.pad_left = Some(pad.0); s.pad_right = Some(pad.0) };
        py(pad: Pixels) => |s| { s.pad_top = Some(pad.0); s.pad_bottom = Some(pad.0) };
        mt(margin: Pixels) => |s| s.margin_top = Some(margin.0);
        my(margin: Pixels) => |s| {
            s.margin_top = Some(margin.0);
            s.margin_bottom = Some(margin.0);
        };
        absolute() => |s| s.absolute = Some(true);
        relative() => |s| s.absolute = Some(false);
        top(inset: Pixels) => |s| s.top = Some(inset.0);
        right(inset: Pixels) => |s| s.right = Some(inset.0);
        bottom(inset: Pixels) => |s| s.bottom = Some(inset.0);
        left(inset: Pixels) => |s| s.left = Some(inset.0);
        top_0() => |s| s.top = Some(0.0);
        right_0() => |s| s.right = Some(0.0);
        bottom_0() => |s| s.bottom = Some(0.0);
        left_0() => |s| s.left = Some(0.0);
        overflow_hidden() => |s| {
            s.overflow_x = Some(Overflow::Hidden);
            s.overflow_y = Some(Overflow::Hidden);
        };
        bg(background: impl Into<Background>) => |s| s.background = Some(background.into());
        border_2() => |s| {
            s.border_top = Some(2.0);
            s.border_right = Some(2.0);
            s.border_bottom = Some(2.0);
            s.border_left = Some(2.0);
        };
        border_color(color: Hsla) => |s| s.border_color = Some(color);
        rounded_full() => |s| {
            s.round_top_left = Some(f32::INFINITY);
            s.round_top_right = Some(f32::INFINITY);
            s.round_bottom_right = Some(f32::INFINITY);
            s.round_bottom_left = Some(f32::INFINITY);
        };
        rounded_tl(radius: Pixels) => |s| s.round_top_left = Some(radius.0);
        rounded_tr(radius: Pixels) => |s| s.round_top_right = Some(radius.0);
        rounded_br(radius: Pixels) => |s| s.round_bottom_right = Some(radius.0);
        rounded_bl(radius: Pixels) => |s| s.round_bottom_left = Some(radius.0);
        shadow(shadow: Vec<BoxShadow>) => |s| s.shadow = Some(shadow);
        opacity(opacity: f32) => |s| s.opacity = Some(opacity);
        cursor(cursor: CursorStyle) => |s| s.cursor = Some(cursor);
        cursor_default() => |s| s.cursor = Some(CursorStyle::Arrow);
        text_color(color: Hsla) => |s| s.text_color = Some(color);
        text_size(size: Pixels) => |s| s.text_size = Some(size.0);
        line_height(height: Pixels) => |s| s.line_height = Some(height.0);
        font_family(family: impl Into<SharedString>) => |s| s.font_family = Some(family.into());
        font(font: Font) => |s| s.font_family = Some(font.family);
        font_weight(weight: FontWeight) => |s| s.font_weight = Some(weight);
        text_right() => |s| s.text_right = Some(true);
        whitespace_nowrap() => |s| s.nowrap = Some(true);
        truncate() => |s| {
            s.overflow_x = Some(Overflow::Hidden);
            s.overflow_y = Some(Overflow::Hidden);
            s.truncate = Some(true);
        };
    }

    borders! {
        border, border_1, [border_top, border_right, border_bottom, border_left];
        border_t, border_t_1, [border_top];
        border_r, border_r_1, [border_right];
        border_b, border_b_1, [border_bottom];
        border_l, border_l_1, [border_left];
    }

    fn p(self, pad: Pixels) -> Self {
        self.px(pad).py(pad)
    }

    fn inset_0(self) -> Self {
        self.top_0().right_0().bottom_0().left_0()
    }

    fn rounded_t(self, radius: Pixels) -> Self {
        self.rounded_tl(radius).rounded_tr(radius)
    }

    fn rounded_b(self, radius: Pixels) -> Self {
        self.rounded_bl(radius).rounded_br(radius)
    }

    fn rounded(self, radius: Pixels) -> Self {
        self.rounded_t(radius).rounded_b(radius)
    }
}

impl Styled for Style {
    fn style(&mut self) -> &mut StyleRefinement {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::px;

    #[test]
    fn a_style_laid_over_another_wins_only_where_it_speaks() {
        let mut rest = Style::default().opacity(0.5).text_size(px(12.0));
        rest.refine(&Style::default().opacity(1.0));
        assert_eq!(rest.opacity, Some(1.0));
        assert_eq!(rest.text_size, Some(12.0));
    }

    #[test]
    fn text_styles_pass_to_children() {
        let parent = TextStyle::default().inherit(&Style::default().text_size(px(13.0)));
        let child = parent.inherit(&Style::default().font_weight(FontWeight::BOLD));
        assert_eq!((child.size, child.weight), (13.0, 700.0));
        assert_eq!(child.line_height(), 21.0, "13 x 1.618, rounded");
    }
}
