use std::cell::Cell;
use std::rc::Rc;
use std::time::Instant;

use gpui::{
    App, Bounds, Canvas, PathBuilder, Pixels, Point, Styled, TextAlign, TextRun, Window, canvas,
    fill, point, px, rgb, size,
};
use m5_fanctl::hardware::{Fan, Trip};
use m5_fanctl::policy::{PowerProfile, targets_for, thermal_permille};
use m5_fanctl::profiles::Profile;

use crate::model::{Limits, MAX_SAMPLE_GAP, Sample};

pub const FAN_A: u32 = 0x56deca;
pub const FAN_B: u32 = 0xb5a6ff;
pub const HEAT: u32 = 0xffc079;
pub const TEXT: u32 = 0xecf1fa;
pub const MUTED: u32 = 0xa2afc5;
pub const GRID: u32 = 0x29354a;
pub const CARD: u32 = 0x151d2b;
pub const BG: u32 = 0x0e1420;

pub type PlotBounds = Rc<Cell<Option<Bounds<Pixels>>>>;

type XY = [f32; 2];

#[derive(Clone, Copy)]
enum Stroke {
    Solid,
    Dashed,
    Dotted,
}

struct Series {
    segments: Vec<Vec<XY>>,
    color: u32,
    style: Stroke,
}

struct Mark {
    position: XY,
    color: u32,
    diamond: bool,
    selected: bool,
}

#[derive(Default)]
pub struct Plot {
    x_ticks: Vec<(f32, String)>,
    y_ticks: Vec<(f32, String)>,
    series: Vec<Series>,
    marks: Vec<Mark>,
    guides: Vec<(XY, XY, u32, Stroke)>,
    cursor: Option<f32>,
    band: Option<(f32, f32)>,
}

impl Plot {
    pub fn curves(
        rule: Option<&Profile>,
        hardware: Option<(&[Fan; 2], &[Trip], i32)>,
        profile: PowerProfile,
        picked: (usize, usize),
        raw: Option<i32>,
        cursor: Option<u32>,
    ) -> Self {
        let mut plot = Self {
            x_ticks: (0..=10)
                .map(|i| (i as f32 / 10., format!("{}°", i * 10)))
                .collect(),
            y_ticks: (0..=4)
                .map(|i| (i as f32 / 4., format!("{}%", i * 25)))
                .collect(),
            band: Some((0.75, 0.80)),
            cursor: cursor.map(|c| c as f32 / 100.),
            ..Self::default()
        };
        for temp in [0.75, 0.80] {
            plot.guides
                .push(([temp, 0.], [temp, 1.], HEAT, Stroke::Dotted));
        }
        if let Some(raw) = raw.filter(|v| (0..=100_000).contains(v)) {
            let x = raw as f32 / 100_000.;
            plot.guides.push(([x, 0.], [x, 1.], FAN_A, Stroke::Dashed));
        }
        let Some((fans, trips, limit)) = hardware else {
            return plot;
        };
        let mut temps: Vec<i32> = (0..=100).map(|t| t * 1000).collect();
        for trip in trips {
            if (1..=100_000).contains(&trip.temp_mc) {
                temps.extend([trip.temp_mc - 1, trip.temp_mc]);
            }
        }
        temps.sort_unstable();
        temps.dedup();
        for stock in [None, Some(profile)] {
            let mut segment = Vec::new();
            for &temp in &temps {
                let rising = rising_state(trips, temp);
                let request = stock.map_or(u16::from(rising) * 100, |p| {
                    thermal_permille(temp, rising, p, limit)
                });
                // No thermal request is not a request for the fan's minimum RPM.
                if request > 0 {
                    segment.push([temp as f32 / 100_000., f32::from(request) / 1000.]);
                }
            }
            plot.series.push(Series {
                segments: vec![segment],
                color: if stock.is_some() { TEXT } else { MUTED },
                style: if stock.is_some() {
                    Stroke::Dashed
                } else {
                    Stroke::Dotted
                },
            });
        }
        let Some(rule) = rule else { return plot };
        let Some(limits) = Limits::from_fans(fans) else {
            return plot;
        };
        let mut below_guard: Vec<_> = (0..80).map(|t| t * 1000).collect();
        below_guard.push(79_999);
        for (fan, color) in [FAN_A, FAN_B].into_iter().enumerate() {
            let project = |temp: i32, rpm: u32| [temp as f32 / 100_000., limits.fraction(fan, rpm)];
            let mut segments: Vec<Vec<XY>> = vec![
                below_guard
                    .iter()
                    .filter_map(|&t| {
                        targets_for(rule, t, fans, false)
                            .0
                            .map(|rpm| project(t, rpm[fan]))
                    })
                    .collect(),
            ];
            if !matches!(rule, Profile::Auto) {
                segments.push(vec![[0.8, 1.], [1., 1.]]);
            }
            plot.series.push(Series {
                segments,
                color,
                style: if fan == 0 {
                    Stroke::Solid
                } else {
                    Stroke::Dashed
                },
            });
            if let Profile::Curve { points } = rule {
                for (i, knot) in points.iter().enumerate() {
                    plot.marks.push(Mark {
                        position: knot_fraction(limits, fan, *knot),
                        color,
                        diamond: fan == 1,
                        selected: picked == (i, fan),
                    });
                }
            }
        }
        // Draw the selected fan's knot on top even when independent RPMs map
        // to the same fraction of each fan's range.
        plot.marks.sort_by_key(|m| m.selected);
        plot
    }

    pub fn history(
        samples: &[&Sample],
        now: Instant,
        seconds: u64,
        rpm_hint: u32,
        cursor: Option<Instant>,
        temperature: bool,
    ) -> Self {
        let mut plot = Self {
            x_ticks: (0..=4)
                .map(|i| {
                    let age = seconds - seconds * i / 4;
                    let label = if age == 0 {
                        "now".into()
                    } else if age >= 60 && age % 60 == 0 {
                        format!("−{}m", age / 60)
                    } else {
                        format!("−{age}s")
                    };
                    (i as f32 / 4., label)
                })
                .collect(),
            cursor: cursor.map(|t| timeline_x(now, seconds, t)),
            ..Self::default()
        };
        if temperature {
            let (lo, hi) = samples
                .iter()
                .flat_map(|s| s.temperature)
                .flatten()
                .fold((20f32, 100f32), |(lo, hi), t| (lo.min(t), hi.max(t)));
            let lo = (lo / 20.).floor() * 20.;
            let hi = (hi / 20.).ceil() * 20.;
            let scaled = |temp| (temp - lo) / (hi - lo);
            plot.y_ticks = (0..=4)
                .map(|i| {
                    let y = i as f32 / 4.;
                    (y, format!("{:.0}°C", lo + y * (hi - lo)))
                })
                .collect();
            for temp in [75., 80.] {
                let y = scaled(temp);
                plot.guides.push(([0., y], [1., y], HEAT, Stroke::Dotted));
            }
            for (fan, color) in [HEAT, TEXT].into_iter().enumerate() {
                plot.history_series(
                    samples,
                    now,
                    seconds,
                    color,
                    if fan == 0 {
                        Stroke::Solid
                    } else {
                        Stroke::Dashed
                    },
                    |s| s.temperature[fan].map(scaled),
                );
            }
        } else {
            let max = samples
                .iter()
                .flat_map(|s| s.actual.into_iter().chain(s.target))
                .flatten()
                .max()
                .unwrap_or(0)
                .max(rpm_hint)
                .max(1000);
            let range = (f64::from(max) / 1000.).ceil() as f32 * 1000.;
            plot.y_ticks = (0..=4)
                .map(|i| {
                    let y = i as f32 / 4.;
                    (y, format!("{:.0}", y * range))
                })
                .collect();
            for (fan, color) in [FAN_A, FAN_B].into_iter().enumerate() {
                plot.history_series(samples, now, seconds, color, Stroke::Dotted, |s| {
                    s.target[fan].map(|rpm| rpm as f32 / range)
                });
                plot.history_series(
                    samples,
                    now,
                    seconds,
                    color,
                    if fan == 0 {
                        Stroke::Solid
                    } else {
                        Stroke::Dashed
                    },
                    |s| s.actual[fan].map(|rpm| rpm as f32 / range),
                );
            }
        }
        plot
    }

    fn history_series(
        &mut self,
        samples: &[&Sample],
        now: Instant,
        seconds: u64,
        color: u32,
        style: Stroke,
        ordinate: impl Fn(&Sample) -> Option<f32>,
    ) {
        let mut segments = Vec::new();
        let mut path = Vec::new();
        let mut previous: Option<Instant> = None;
        for sample in samples {
            let y = ordinate(sample);
            if !path.is_empty()
                && (y.is_none()
                    || sample.starts_segment
                    || previous.is_some_and(|p| sample.time.duration_since(p) > MAX_SAMPLE_GAP))
            {
                segments.push(std::mem::take(&mut path));
            }
            if let Some(y) = y {
                path.push([timeline_x(now, seconds, sample.time), y]);
            }
            previous = Some(sample.time);
        }
        if !path.is_empty() {
            segments.push(path);
        }
        self.series.push(Series {
            segments,
            color,
            style,
        });
    }

    pub fn canvas(self, bounds: PlotBounds, height: f32) -> Canvas<Bounds<Pixels>> {
        canvas(
            move |outer, _, _| {
                let inner = Bounds {
                    origin: outer.origin + point(px(49.), px(12.)),
                    size: size(
                        (outer.size.width - px(77.)).max(px(1.)),
                        (outer.size.height - px(35.)).max(px(1.)),
                    ),
                };
                bounds.set(Some(inner));
                inner
            },
            move |_, inner, window, cx| self.paint(inner, window, cx),
        )
        .w_full()
        .h(px(height))
    }

    fn paint(self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
        let project = |pos| project(bounds, pos);
        if let Some((from, to)) = self.band {
            window.paint_quad(fill(
                Bounds::from_corners(project([from, 1.]), project([to, 0.])),
                rgb(0x28272f),
            ));
        }
        for (x, label) in self.x_ticks {
            line(
                window,
                [project([x, 0.]), project([x, 1.])],
                GRID,
                Stroke::Solid,
                1.,
            );
            let origin = project([x, 0.]) + point(px(-20.), px(5.));
            axis_label(window, cx, origin, TextAlign::Center, px(40.), label);
        }
        for (y, label) in self.y_ticks {
            line(
                window,
                [project([0., y]), project([1., y])],
                GRID,
                Stroke::Solid,
                1.,
            );
            let origin = project([0., y]) + point(px(-48.), px(-7.));
            axis_label(window, cx, origin, TextAlign::Right, px(42.), label);
        }
        for (start, end, color, style) in self.guides {
            line(window, [project(start), project(end)], color, style, 1.);
        }
        for series in self.series {
            for segment in series.segments {
                if let [point] = segment.as_slice() {
                    marker(window, project(*point), series.color, 2.5, false);
                } else {
                    line(
                        window,
                        segment.into_iter().map(project),
                        series.color,
                        series.style,
                        1.8,
                    );
                }
            }
        }
        if let Some(x) = self.cursor {
            line(
                window,
                [project([x, 0.]), project([x, 1.])],
                TEXT,
                Stroke::Dotted,
                1.,
            );
        }
        for mark in self.marks {
            if mark.selected {
                marker(window, project(mark.position), TEXT, 8., mark.diamond);
            }
            marker(window, project(mark.position), mark.color, 5., mark.diamond);
        }
    }
}

pub fn rising_state(trips: &[Trip], temp: i32) -> u8 {
    trips.iter().filter(|t| temp >= t.temp_mc).count().min(10) as u8
}

pub fn knot_fraction(limits: Limits, fan: usize, knot: [u32; 3]) -> [f32; 2] {
    [knot[0] as f32 / 100., limits.fraction(fan, knot[fan + 1])]
}

pub fn project(bounds: Bounds<Pixels>, [x, y]: XY) -> Point<Pixels> {
    bounds.origin + point(bounds.size.width * x, bounds.size.height * (1. - y))
}

pub fn fraction(bounds: Bounds<Pixels>, mouse: Point<Pixels>) -> XY {
    let delta = mouse - bounds.origin;
    [
        (delta.x / bounds.size.width).clamp(0., 1.),
        (1. - delta.y / bounds.size.height).clamp(0., 1.),
    ]
}

fn timeline_x(now: Instant, seconds: u64, time: Instant) -> f32 {
    (1. - now.duration_since(time).as_secs_f32() / seconds as f32).clamp(0., 1.)
}

fn line(
    window: &mut Window,
    points: impl IntoIterator<Item = Point<Pixels>>,
    color: u32,
    style: Stroke,
    width: f32,
) {
    let mut points = points.into_iter();
    let Some(start) = points.next() else { return };
    let path = PathBuilder::stroke(px(width));
    let mut path = match style {
        Stroke::Solid => path,
        Stroke::Dashed => path.dash_array(&[px(6.), px(4.)]),
        Stroke::Dotted => path.dash_array(&[px(2.), px(4.)]),
    };
    path.move_to(start);
    for pos in points {
        path.line_to(pos);
    }
    if let Ok(path) = path.build() {
        window.paint_path(path, rgb(color));
    }
}

fn marker(window: &mut Window, at: Point<Pixels>, color: u32, radius: f32, diamond: bool) {
    let mut path = PathBuilder::fill();
    let sides = if diamond { 4 } else { 12 };
    for i in 0..sides {
        let angle = i as f32 * std::f32::consts::TAU / sides as f32;
        let vertex = at + point(px(radius * angle.cos()), px(radius * angle.sin()));
        if i == 0 {
            path.move_to(vertex)
        } else {
            path.line_to(vertex)
        }
    }
    path.close();
    if let Ok(path) = path.build() {
        window.paint_path(path, rgb(color));
    }
}

fn axis_label(
    window: &mut Window,
    cx: &mut App,
    origin: Point<Pixels>,
    align: TextAlign,
    width: Pixels,
    text: String,
) {
    let run = TextRun {
        len: text.len(),
        font: gpui::font("sans-serif"),
        color: rgb(MUTED).into(),
        ..Default::default()
    };
    let label = window
        .text_system()
        .shape_line(text.into(), px(11.), &[run], None);
    let _ = label.paint(origin, px(14.), align, Some(width), window, cx);
}
