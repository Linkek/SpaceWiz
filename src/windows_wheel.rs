use eframe::egui::{self, Event, MouseWheelUnit, TouchPhase};
use windows_sys::Win32::UI::WindowsAndMessaging::{SPI_GETWHEELSCROLLLINES, SystemParametersInfoW};

const WHEEL_PAGESCROLL: u32 = u32::MAX;

pub fn apply_system_scroll_lines(ctx: &egui::Context, input: &mut egui::RawInput) {
    let screen = input.screen_rect;
    apply_scroll_lines(&mut input.events, || {
        read_scroll_lines().map(|lines| {
            let viewport_height = screen.unwrap_or_else(|| ctx.viewport_rect()).height();
            let points_per_line = ctx.options(|options| options.input_options.line_scroll_speed);
            ScrollLines::from_preference(lines, points_per_line, viewport_height)
        })
    });
}

fn apply_scroll_lines(events: &mut Vec<Event>, read_preference: impl Fn() -> Option<ScrollLines>) {
    let mut settings = None;
    events.retain_mut(|event| {
        let Event::MouseWheel {
            unit,
            delta,
            phase: TouchPhase::Move,
            modifiers,
        } = event
        else {
            return true;
        };
        // winit reports vertical WM_MOUSEWHEEL detents, including fractions, as line deltas.
        if *unit != MouseWheelUnit::Line || delta.x != 0.0 || delta.y == 0.0 || !modifiers.is_none()
        {
            return true;
        }
        let settings = settings.get_or_insert_with(&read_preference);
        match *settings {
            Some(ScrollLines::Disabled) => false,
            Some(ScrollLines::Page) => {
                *unit = MouseWheelUnit::Page;
                true
            }
            Some(ScrollLines::Lines(lines)) => {
                delta.y *= lines as f32;
                true
            }
            None => true,
        }
    });
}

fn read_scroll_lines() -> Option<u32> {
    let mut lines = 0_u32;
    // This GET action writes one UINT through pvParam.
    let success =
        unsafe { SystemParametersInfoW(SPI_GETWHEELSCROLLLINES, 0, (&raw mut lines).cast(), 0) };
    (success != 0).then_some(lines)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScrollLines {
    Disabled,
    Lines(u32),
    Page,
}

impl ScrollLines {
    fn from_preference(lines: u32, points_per_line: f32, viewport_height: f32) -> Self {
        if lines == 0 {
            Self::Disabled
        } else if lines == WHEEL_PAGESCROLL || lines as f32 * points_per_line >= viewport_height {
            Self::Page
        } else {
            Self::Lines(lines)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use egui::{Modifiers, Vec2, vec2};

    use super::*;

    fn wheel(unit: MouseWheelUnit, delta: Vec2, phase: TouchPhase, modifiers: Modifiers) -> Event {
        Event::MouseWheel {
            unit,
            delta,
            phase,
            modifiers,
        }
    }

    fn line(detents: f32) -> Event {
        wheel(
            MouseWheelUnit::Line,
            vec2(0.0, detents),
            TouchPhase::Move,
            Modifiers::NONE,
        )
    }

    #[test]
    fn settings_affect_only_unmodified_vertical_line_wheels() {
        let unchanged = [
            wheel(
                MouseWheelUnit::Line,
                vec2(1.0, 0.0),
                TouchPhase::Move,
                Modifiers::NONE,
            ),
            wheel(
                MouseWheelUnit::Line,
                vec2(1.0, -0.5),
                TouchPhase::Move,
                Modifiers::NONE,
            ),
            wheel(
                MouseWheelUnit::Line,
                vec2(0.0, 1.0),
                TouchPhase::Move,
                Modifiers::CTRL,
            ),
            wheel(
                MouseWheelUnit::Line,
                vec2(0.0, 1.0),
                TouchPhase::Move,
                Modifiers::SHIFT,
            ),
            wheel(
                MouseWheelUnit::Point,
                vec2(0.0, 0.5),
                TouchPhase::Move,
                Modifiers::NONE,
            ),
            wheel(
                MouseWheelUnit::Line,
                vec2(0.0, 0.5),
                TouchPhase::Start,
                Modifiers::NONE,
            ),
        ];
        let mut events = unchanged.to_vec();
        apply_scroll_lines(&mut events, || {
            panic!("skip preference lookups for other input")
        });
        assert_eq!(events, unchanged);
        events.extend([line(-1.0), line(0.25)]);
        let reads = Cell::new(0);
        apply_scroll_lines(&mut events, || {
            reads.set(reads.get() + 1);
            Some(ScrollLines::Lines(3))
        });
        assert_eq!(reads.get(), 1);
        assert_eq!(events[..unchanged.len()], unchanged);
        assert_eq!(events[unchanged.len()..], [line(-3.0), line(0.75)]);

        let mut events = unchanged.to_vec();
        events.push(line(-1.0));
        apply_scroll_lines(&mut events, || Some(ScrollLines::Disabled));
        assert_eq!(events, unchanged);
        events.push(line(-1.0));
        apply_scroll_lines(&mut events, || None);
        assert_eq!(events.last(), Some(&line(-1.0)));
    }

    fn scroll_fixture(settings: Option<ScrollLines>) -> (f32, f32) {
        let ctx = egui::Context::default();
        let mut first_frame = 0.0;
        let mut total = 0.0;
        for frame in 0..60 {
            let mut events = if frame == 0 { vec![line(-1.0)] } else { vec![] };
            apply_scroll_lines(&mut events, || settings);
            let _ = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        vec2(790.0, 540.0),
                    )),
                    time: Some(f64::from(frame) / 60.0),
                    events,
                    ..Default::default()
                },
                |ui| {
                    let delta = ui.input(|input| input.smooth_scroll_delta().y);
                    if frame == 0 {
                        first_frame = delta;
                    }
                    total += delta;
                },
            );
        }
        (first_frame, total)
    }

    #[test]
    fn single_notch_uses_the_preference_and_caps_at_one_viewport_page() {
        let (original_first, original_total) = scroll_fixture(None);
        let (first, total) = scroll_fixture(Some(ScrollLines::from_preference(3, 40.0, 540.0)));
        assert!((original_first + 12.75).abs() < 0.1);
        assert!((original_total + 40.0).abs() < 0.1);
        assert!((first + 38.24).abs() < 0.1);
        assert!((total + 120.0).abs() < 0.1);
        assert_eq!(scroll_fixture(Some(ScrollLines::Disabled)), (0.0, 0.0));
        for setting in [14, WHEEL_PAGESCROLL] {
            let preference = ScrollLines::from_preference(setting, 40.0, 540.0);
            assert_eq!(preference, ScrollLines::Page);
            let (_, total) = scroll_fixture(Some(preference));
            assert!((total + 540.0).abs() < 0.1);
        }
        let mut events = vec![line(0.5)];
        apply_scroll_lines(&mut events, || Some(ScrollLines::Page));
        assert_eq!(
            events,
            [wheel(
                MouseWheelUnit::Page,
                vec2(0.0, 0.5),
                TouchPhase::Move,
                Modifiers::NONE,
            )],
        );
    }
}
