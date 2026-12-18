//! One coordinate mapping for touch and absolute pointers.
//!
//! libinput already applies the device's calibration matrix before the
//! `*_transformed` calls, so this stage only applies display orientation
//! (rotation and axis swaps) and the logical scale factor. Relative pointer
//! motion uses the same rotation without the absolute translation.

use anyhow::{Result, ensure};
use gpui::{Pixels, Point, point, px};

/// Clockwise rotation of the displayed image relative to the panel's native
/// scan-out orientation. Input is rotated by the same angle so that a touch
/// lands under the drawn element.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Rotation {
    #[default]
    None,
    Clockwise90,
    Clockwise180,
    Clockwise270,
}

impl Rotation {
    /// Whether the logical width and height are exchanged.
    pub fn swaps_axes(self) -> bool {
        matches!(self, Self::Clockwise90 | Self::Clockwise270)
    }
}

/// The display geometry an input device is mapped onto.
///
/// `width` and `height` are the native scan-out pixels of the selected mode,
/// before rotation. `scale` is the GPUI scale factor, so the resulting
/// positions are in GPUI logical pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct InputMapping {
    width: f32,
    height: f32,
    scale: f32,
    rotation: Rotation,
}

impl InputMapping {
    pub fn new(width: f32, height: f32, scale: f32, rotation: Rotation) -> Result<Self> {
        ensure!(
            width.is_finite() && width > 0. && height.is_finite() && height > 0.,
            "invalid input geometry {width}x{height}"
        );
        ensure!(
            scale.is_finite() && scale > 0.,
            "invalid input scale {scale}"
        );
        Ok(Self {
            width,
            height,
            scale,
            rotation,
        })
    }

    pub fn width(self) -> f32 {
        self.width
    }
    pub fn height(self) -> f32 {
        self.height
    }
    pub fn scale(self) -> f32 {
        self.scale
    }
    pub fn rotation(self) -> Rotation {
        self.rotation
    }

    pub fn set_rotation(&mut self, rotation: Rotation) {
        self.rotation = rotation;
    }

    /// Logical size after rotation and scale.
    pub fn logical_size(self) -> (f32, f32) {
        let (w, h) = (self.width, self.height);
        if self.rotation.swaps_axes() {
            (h / self.scale, w / self.scale)
        } else {
            (w / self.scale, h / self.scale)
        }
    }

    /// Map a position in native scan-out pixels to logical window pixels.
    ///
    /// Positions outside the display are clamped: a touch at the very edge
    /// still targets the edge element instead of a negative coordinate.
    pub fn map(self, x: f32, y: f32) -> Point<Pixels> {
        let (x, y) = if x.is_finite() && y.is_finite() {
            (x, y)
        } else {
            log::warn!("non-finite input coordinate, using origin");
            (0., 0.)
        };
        let (w, h) = (self.width, self.height);
        let rotated = match self.rotation {
            Rotation::None => (x, y),
            // The image turned clockwise, so the input turns with it.
            Rotation::Clockwise90 => (h - y, x),
            Rotation::Clockwise180 => (w - x, h - y),
            Rotation::Clockwise270 => (y, w - x),
        };
        let (lw, lh) = self.logical_size();
        point(
            px((rotated.0 / self.scale).clamp(0., lw)),
            px((rotated.1 / self.scale).clamp(0., lh)),
        )
    }

    /// Rotate a relative delta (same units on input and output), without
    /// scaling or clamping.
    pub fn rotate_delta(self, dx: f32, dy: f32) -> (f32, f32) {
        match self.rotation {
            Rotation::None => (dx, dy),
            Rotation::Clockwise90 => (-dy, dx),
            Rotation::Clockwise180 => (-dx, -dy),
            Rotation::Clockwise270 => (dy, -dx),
        }
    }

    /// Rotate and scale a relative pointer delta into logical pixels.
    pub fn map_delta(self, dx: f32, dy: f32) -> Point<Pixels> {
        let (dx, dy) = self.rotate_delta(dx, dy);
        point(px(dx / self.scale), px(dy / self.scale))
    }

    /// Clamp an already logical position to the current logical bounds.
    pub fn clamp(self, position: Point<Pixels>) -> Point<Pixels> {
        let (w, h) = self.logical_size();
        point(
            px(position.x.as_f32().clamp(0., w)),
            px(position.y.as_f32().clamp(0., h)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mapping(rotation: Rotation) -> InputMapping {
        InputMapping::new(1000., 500., 1., rotation).unwrap()
    }

    fn close(a: Point<Pixels>, b: (f32, f32)) -> bool {
        (a.x.as_f32() - b.0).abs() < 0.01 && (a.y.as_f32() - b.1).abs() < 0.01
    }

    #[test]
    fn corners_and_centre_at_all_four_angles() {
        let corners = [(0., 0.), (1000., 0.), (0., 500.), (1000., 500.)];
        let expected = [
            // None
            [(0., 0.), (1000., 0.), (0., 500.), (1000., 500.)],
            // Clockwise 90: logical size 500 x 1000
            [(500., 0.), (500., 1000.), (0., 0.), (0., 1000.)],
            // Clockwise 180
            [(1000., 500.), (0., 500.), (1000., 0.), (0., 0.)],
            // Clockwise 270: logical size 500 x 1000
            [(0., 1000.), (0., 0.), (500., 1000.), (500., 0.)],
        ];
        for (rotation, expected) in [
            Rotation::None,
            Rotation::Clockwise90,
            Rotation::Clockwise180,
            Rotation::Clockwise270,
        ]
        .into_iter()
        .zip(expected)
        {
            let m = mapping(rotation);
            for ((x, y), expected) in corners.into_iter().zip(expected) {
                assert!(close(m.map(x, y), expected), "{rotation:?} ({x},{y})");
            }
            let centre = if rotation.swaps_axes() {
                (250., 500.)
            } else {
                (500., 250.)
            };
            assert!(close(m.map(500., 250.), centre));
        }
    }

    #[test]
    fn scale_divides_positions_and_bounds() {
        let m = InputMapping::new(1000., 500., 2., Rotation::None).unwrap();
        assert_eq!(m.logical_size(), (500., 250.));
        assert!(close(m.map(1000., 500.), (500., 250.)));
        // Out-of-range input is clamped to the logical bounds.
        assert!(close(m.map(-10., 900.), (0., 250.)));
        assert!(close(m.map(f32::NAN, 10.), (0., 0.)));
        let rotated = InputMapping::new(1000., 500., 2., Rotation::Clockwise90).unwrap();
        assert_eq!(rotated.logical_size(), (250., 500.));
        assert!(close(rotated.map(1000., 500.), (0., 500.)));
    }

    #[test]
    fn deltas_rotate_without_translation_and_scale() {
        let m = mapping(Rotation::Clockwise90);
        assert_eq!(m.rotate_delta(1., 0.), (0., 1.));
        assert_eq!(m.rotate_delta(0., 1.), (-1., 0.));
        let scaled = InputMapping::new(1000., 500., 2., Rotation::Clockwise180).unwrap();
        let delta = scaled.map_delta(10., -4.);
        assert_eq!((delta.x.as_f32(), delta.y.as_f32()), (-5., 2.));
    }

    #[test]
    fn rejects_degenerate_geometry() {
        for (w, h, s) in [
            (0., 500., 1.),
            (1000., -1., 1.),
            (1000., 500., 0.),
            (f32::NAN, 500., 1.),
            (1000., 500., f32::INFINITY),
        ] {
            assert!(InputMapping::new(w, h, s, Rotation::None).is_err());
        }
    }
}
