//! Lengths, points and colours.

use std::ops::{Add, AddAssign, Div, Mul, Neg, Sub};

#[derive(Clone, Copy, Debug, Default, PartialEq, PartialOrd)]
pub struct Pixels(pub(crate) f32);

pub const fn px(value: f32) -> Pixels {
    Pixels(value)
}

impl From<Pixels> for f32 {
    fn from(value: Pixels) -> f32 {
        value.0
    }
}

impl From<f32> for Pixels {
    fn from(value: f32) -> Pixels {
        Pixels(value)
    }
}

impl Add for Pixels {
    type Output = Self;
    fn add(self, other: Self) -> Self {
        Pixels(self.0 + other.0)
    }
}

impl AddAssign for Pixels {
    fn add_assign(&mut self, other: Self) {
        self.0 += other.0;
    }
}

impl Sub for Pixels {
    type Output = Self;
    fn sub(self, other: Self) -> Self {
        Pixels(self.0 - other.0)
    }
}

impl Mul<f32> for Pixels {
    type Output = Self;
    fn mul(self, by: f32) -> Self {
        Pixels(self.0 * by)
    }
}

impl Div<f32> for Pixels {
    type Output = Self;
    fn div(self, by: f32) -> Self {
        Pixels(self.0 / by)
    }
}

impl Neg for Pixels {
    type Output = Self;
    fn neg(self) -> Self {
        Pixels(-self.0)
    }
}

/// A length that may depend on the parent or on the content.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Length {
    Px(f32),
    Fraction(f32),
}

impl From<Pixels> for Length {
    fn from(value: Pixels) -> Self {
        Length::Px(value.0)
    }
}

/// A fraction of the parent: `relative(0.5)` is half.
pub const fn relative(fraction: f32) -> Length {
    Length::Fraction(fraction)
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Point<T> {
    pub x: T,
    pub y: T,
}

pub const fn point<T>(x: T, y: T) -> Point<T> {
    Point { x, y }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Size<T> {
    pub width: T,
    pub height: T,
}

pub const fn size<T>(width: T, height: T) -> Size<T> {
    Size { width, height }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Bounds<T> {
    pub origin: Point<T>,
    pub size: Size<T>,
}

impl Bounds<Pixels> {
    pub fn right(&self) -> Pixels {
        self.origin.x + self.size.width
    }

    pub fn bottom(&self) -> Pixels {
        self.origin.y + self.size.height
    }

    pub fn intersects(&self, other: &Self) -> bool {
        self.origin.x < other.right()
            && other.origin.x < self.right()
            && self.origin.y < other.bottom()
            && other.origin.y < self.bottom()
    }

    /// A rectangle of `size` in the middle of the main display.
    pub fn centered(_display: Option<()>, size: Size<Pixels>, cx: &crate::App) -> Self {
        let screen = cx
            .displays()
            .first()
            .map(|display| display.bounds())
            .unwrap_or_default();
        Bounds {
            origin: point(
                screen.origin.x + (screen.size.width - size.width) / 2.0,
                screen.origin.y + (screen.size.height - size.height) / 2.0,
            ),
            size,
        }
    }
}

/// Hue, saturation, lightness and opacity, each from 0 to 1.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Hsla {
    pub h: f32,
    pub s: f32,
    pub l: f32,
    pub a: f32,
}

pub const fn hsla(h: f32, s: f32, l: f32, a: f32) -> Hsla {
    Hsla { h, s, l, a }
}

pub const fn transparent_black() -> Hsla {
    hsla(0.0, 0.0, 0.0, 0.0)
}

impl Hsla {
    /// This colour with its opacity multiplied by `factor`.
    pub fn opacity(&self, factor: f32) -> Hsla {
        Hsla {
            a: self.a * factor.clamp(0.0, 1.0),
            ..*self
        }
    }

    pub(crate) fn to_coffee(self) -> coffee::Color {
        let hue = self.h.rem_euclid(1.0) * 6.0;
        let chroma = (1.0 - (2.0 * self.l - 1.0).abs()) * self.s;
        let x = chroma * (1.0 - (hue % 2.0 - 1.0).abs());
        let (r, g, b) = match hue as u32 {
            0 => (chroma, x, 0.0),
            1 => (x, chroma, 0.0),
            2 => (0.0, chroma, x),
            3 => (0.0, x, chroma),
            4 => (x, 0.0, chroma),
            _ => (chroma, 0.0, x),
        };
        let m = self.l - chroma / 2.0;
        coffee::Color {
            r: (r + m).clamp(0.0, 1.0),
            g: (g + m).clamp(0.0, 1.0),
            b: (b + m).clamp(0.0, 1.0),
            a: self.a.clamp(0.0, 1.0),
        }
    }
}

/// What fills an element: one colour or a gradient of two.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Background {
    Solid(Hsla),
    Linear {
        /// Degrees, 0 toward the top and 90 toward the right, as CSS.
        angle: f32,
        from: LinearColorStop,
        to: LinearColorStop,
    },
}

impl From<Hsla> for Background {
    fn from(color: Hsla) -> Self {
        Background::Solid(color)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LinearColorStop {
    pub color: Hsla,
    pub percentage: f32,
}

pub fn linear_color_stop(color: Hsla, percentage: f32) -> LinearColorStop {
    LinearColorStop { color, percentage }
}

pub fn linear_gradient(angle: f32, from: LinearColorStop, to: LinearColorStop) -> Background {
    Background::Linear { angle, from, to }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Radians(pub f32);

pub const fn radians(value: f32) -> Radians {
    Radians(value)
}

/// How an icon is turned.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Transformation {
    pub(crate) rotate: Radians,
}

impl Transformation {
    pub fn rotate(rotate: impl Into<Radians>) -> Self {
        Transformation {
            rotate: rotate.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hsla_converts_to_the_same_rgb_as_css() {
        // hsl(210 50% 40%) is #336699.
        let color = hsla(210.0 / 360.0, 0.5, 0.4, 0.5).to_coffee();
        for (got, want) in [
            (color.r, 0.2),
            (color.g, 0.4),
            (color.b, 0.6),
            (color.a, 0.5),
        ] {
            assert!((got - want).abs() < 1e-4, "{got} is not {want}");
        }
        let white = hsla(0.0, 0.0, 1.0, 1.0).to_coffee();
        assert_eq!((white.r, white.g, white.b), (1.0, 1.0, 1.0));
    }
}
