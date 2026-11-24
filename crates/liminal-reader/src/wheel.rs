//! Wheel and touchpad input, read once and read whole.
//!
//! The reader keeps its own scroll model: positions, kinetics, autoscroll,
//! anchors and what the renderer is told are all still decided there. What
//! this module replaces is only the first step, deciding how far a wheel
//! movement goes. That is liminalkit's wheel interpreter, which keeps the
//! fraction of a notch a touchpad reports, honours the system's lines per
//! notch, and makes a wheel that is being spun cover more ground per notch
//! than one being clicked. Its answer is a distance in pixels, which goes
//! into the model as a [`ScrollCommand::WheelPixels`] like any other.
//!
//! [`ScrollCommand::WheelPixels`]: crate::scroll::ScrollCommand::WheelPixels

use std::time::Instant;

use liminalkit_shell::Modifiers;
use liminalkit_shell::scroll::{
    GesturePhase, Interpreted, ModifierKey, Units, WheelInterpreter, WheelProfile, WheelSample,
    Zoom,
};
use winit::event::{MouseScrollDelta, TouchPhase};
use winit::keyboard::ModifiersState;

use crate::geometry::Vec2d;

/// Height of one outline row, in window pixels.
pub const OUTLINE_ROW: f64 = 24.0;

/// What a document wheel sample turned out to be: scroll or `Ctrl + wheel` zoom.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WheelAction {
    Scroll(Vec2d),
    Zoom(Zoom),
}

/// Turns the window's wheel events into distances or zoom deltas.
#[derive(Debug)]
pub struct WheelReader {
    interpreter: WheelInterpreter,
    /// Samples are stamped relative to this.
    epoch: Instant,
    /// Outline movement that does not yet make a whole row.
    outline_carry: f64,
}

impl WheelReader {
    pub fn new(now: Instant) -> Self {
        Self {
            interpreter: WheelInterpreter::new(Self::profile()),
            epoch: now,
            outline_carry: 0.0,
        }
    }

    /// A long document wants a spun wheel to travel. `Ctrl + wheel` reports
    /// `Interpreted::Zoom` so the viewer can unify single-page magnification
    /// with the multi-page overview grids.
    fn profile() -> WheelProfile {
        WheelProfile {
            zoom_modifier: Some(ModifierKey::Control),
            ..WheelProfile::accelerated()
        }
    }

    /// The event as a sample: its own unit, its phase, the modifiers held
    /// and when it arrived. On Windows the wheel message's 120ths are
    /// recovered, so a touchpad's small deltas stay small.
    pub fn sample(
        &self,
        delta: MouseScrollDelta,
        phase: TouchPhase,
        modifiers: ModifiersState,
        now: Instant,
    ) -> WheelSample {
        let at = now.saturating_duration_since(self.epoch);
        let phase = match phase {
            TouchPhase::Started => GesturePhase::Started,
            TouchPhase::Moved => GesturePhase::Moved,
            TouchPhase::Ended => GesturePhase::Ended,
            TouchPhase::Cancelled => GesturePhase::Cancelled,
        };
        match delta {
            MouseScrollDelta::LineDelta(x, y) => {
                WheelSample::from_lines(x, y, cfg!(target_os = "windows"), phase, at)
            }
            MouseScrollDelta::PixelDelta(position) => {
                WheelSample::from_pixels(position.x, position.y, phase, at)
            }
        }
        .with_modifiers(Modifiers {
            shift: modifiers.shift_key(),
            control: modifiers.control_key(),
            alt: modifiers.alt_key(),
            logo: modifiers.super_key(),
        })
    }

    /// Interpret `sample` over the document canvas: either a pixel scroll
    /// displacement or a `Ctrl + wheel` zoom delta.
    pub fn document_action(
        &mut self,
        sample: &WheelSample,
        notch_distance: f64,
        viewport: Vec2d,
    ) -> WheelAction {
        let line = notch_distance / 3.0;
        let units = Units::pixels((line, line), (viewport.x, viewport.y));
        match self.interpreter.interpret(sample, &units) {
            Interpreted::Scroll(scroll) => WheelAction::Scroll(Vec2d {
                x: scroll.displacement.0,
                y: scroll.displacement.1,
            }),
            Interpreted::Zoom(zoom) => WheelAction::Zoom(zoom),
        }
    }

    /// How far `sample` moves the document, in the scroll model's pixels and
    /// in the direction its position moves.
    ///
    /// `notch_distance` is the model's wheel distance setting: what one notch
    /// is worth with the system at its usual three lines a notch. `viewport`
    /// is used when the system is set to a page per notch.
    pub fn document(
        &mut self,
        sample: &WheelSample,
        notch_distance: f64,
        viewport: Vec2d,
    ) -> Vec2d {
        match self.document_action(sample, notch_distance, viewport) {
            WheelAction::Scroll(moved) => moved,
            WheelAction::Zoom(_) => Vec2d { x: 0.0, y: 0.0 },
        }
    }

    /// How many whole outline rows `sample` scrolls, positive down the list.
    ///
    /// A notch is three rows. Anything less than a row is kept until it
    /// makes one, so a touchpad scrolls the outline at the speed of the
    /// stroke; it used to jump three rows for every event, however small.
    pub fn outline_rows(&mut self, sample: &WheelSample, visible: f64) -> i32 {
        let units = Units::pixels((OUTLINE_ROW, OUTLINE_ROW), (0.0, visible));
        let Interpreted::Scroll(scroll) = self.interpreter.interpret(sample, &units) else {
            return 0;
        };
        self.outline_carry += scroll.displacement.1;
        let rows = (self.outline_carry / OUTLINE_ROW).trunc();
        self.outline_carry -= rows * OUTLINE_ROW;
        rows as i32
    }

    /// The view was moved some other way: a jump, a drag, a key. The next
    /// notch starts a fresh roll and is not accelerated by one that ended
    /// somewhere else.
    pub fn interrupt(&mut self) {
        self.interpreter.interrupt();
        self.outline_carry = 0.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const VIEW: Vec2d = Vec2d { x: 900.0, y: 700.0 };

    fn wheel(reader: &WheelReader, raw: f32, ms: u64) -> WheelSample {
        reader.sample(
            MouseScrollDelta::LineDelta(0.0, raw / 120.0),
            TouchPhase::Moved,
            ModifiersState::empty(),
            reader.epoch + Duration::from_millis(ms),
        )
    }

    #[test]
    fn one_notch_is_the_wheel_distance_setting_and_a_fraction_is_a_fraction() {
        let mut reader = WheelReader::new(Instant::now());
        let notch = wheel(&reader, -120.0, 0);
        let moved = reader.document(&notch, 42.0, VIEW);
        assert!((moved.y - 42.0).abs() < 1e-9, "{}", moved.y);
        assert_eq!(moved.x, 0.0);

        // A touchpad on Windows: a few 120ths every 18 ms. Forty threes are
        // one notch, to the pixel, where each used to be a whole line.
        let mut reader = WheelReader::new(Instant::now());
        let mut total = 0.0;
        for step in 0..40 {
            let sample = wheel(&reader, -3.0, step * 18);
            total += reader.document(&sample, 42.0, VIEW).y;
        }
        if cfg!(target_os = "windows") {
            assert!((total - 42.0).abs() < 1e-9, "{total}");
        }
    }

    #[test]
    fn a_spun_wheel_travels_further_per_notch_than_a_clicked_one() {
        let mut clicked = WheelReader::new(Instant::now());
        let mut spun = WheelReader::new(Instant::now());
        let (mut slow, mut fast) = (0.0, 0.0);
        for step in 0..12 {
            let sample = wheel(&clicked, -120.0, step * 400);
            slow += clicked.document(&sample, 42.0, VIEW).y;
            let sample = wheel(&spun, -120.0, step * 20);
            fast += spun.document(&sample, 42.0, VIEW).y;
        }
        assert!((slow - 12.0 * 42.0).abs() < 1e-9, "clicked: {slow}");
        assert!(fast > slow * 2.0, "spun: {fast} against {slow}");
        // And the first notch of the roll went exactly one step.
        let mut fresh = WheelReader::new(Instant::now());
        let first = wheel(&fresh, -120.0, 0);
        assert!((fresh.document(&first, 42.0, VIEW).y - 42.0).abs() < 1e-9);
    }

    #[test]
    fn a_jump_ends_the_roll() {
        let mut reader = WheelReader::new(Instant::now());
        for step in 0..10 {
            let sample = wheel(&reader, -120.0, step * 20);
            reader.document(&sample, 42.0, VIEW);
        }
        reader.interrupt();
        let next = wheel(&reader, -120.0, 220);
        assert!((reader.document(&next, 42.0, VIEW).y - 42.0).abs() < 1e-9);
    }

    #[test]
    fn pixel_deltas_pass_straight_through() {
        let mut reader = WheelReader::new(Instant::now());
        let sample = reader.sample(
            MouseScrollDelta::PixelDelta(winit::dpi::PhysicalPosition::new(1.5, -0.25)),
            TouchPhase::Moved,
            ModifiersState::empty(),
            reader.epoch,
        );
        let moved = reader.document(&sample, 42.0, VIEW);
        assert_eq!((moved.x, moved.y), (-1.5, 0.25));
    }

    #[test]
    fn the_outline_moves_three_rows_a_notch_and_slowly_under_a_touchpad() {
        let mut reader = WheelReader::new(Instant::now());
        let notch = wheel(&reader, -120.0, 0);
        assert_eq!(reader.outline_rows(&notch, 600.0), 3);
        let back = wheel(&reader, 120.0, 2_000);
        assert_eq!(reader.outline_rows(&back, 600.0), -3);

        if cfg!(target_os = "windows") {
            // Forty small touchpad deltas add up to one notch: three rows in
            // all, not three rows each.
            let mut reader = WheelReader::new(Instant::now());
            let mut rows = 0;
            for step in 0..40 {
                let sample = wheel(&reader, -3.0, step * 18);
                rows += reader.outline_rows(&sample, 600.0);
            }
            assert_eq!(rows, 3);
        }
    }
}
