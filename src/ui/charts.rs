use std::time::Duration;

use ratatui::Frame;
use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols::Marker;
use ratatui::text::{Line, Span};
use ratatui::widgets::canvas::{Canvas, Context, Line as CanvasLine, Painter, Shape};
use ratatui::widgets::{Axis, Chart, Dataset, GraphType, Paragraph, Wrap};

use crate::hardware::{Fan, Snapshot, Trip};
use crate::policy::{PowerProfile, rpm_for, targets_for, thermal_permille};
use crate::profiles::{Profile, Scope};
use crate::rpm_edit::RpmUnit;

use super::editor::fan_bounds;
use super::{
    App, Button, F1, F2, HitMap, KnotHit, MUTED, PLOT_MAX_MC, Plot, STOCK, TEMP, Tab, reading,
    rounded, status_temp,
};

pub(super) const WINDOWS: [u64; 3] = [60, 300, 600];
const GAP: Duration = Duration::from_millis(1500);
const FAN_COLORS: [Color; 2] = [F1, F2];
const FAN_MARKS: [&str; 2] = ["○", "◆"];

fn tint(app: &App<'_>, color: Color) -> Style {
    Style::default().fg(app.color(color))
}

fn row(area: Rect, offset: u16) -> Rect {
    if offset >= area.height {
        return Rect::default();
    }
    Rect::new(area.x, area.y + offset, area.width, 1)
}

fn switch(
    frame: &mut Frame<'_>,
    app: &App<'_>,
    hits: &mut HitMap,
    area: Rect,
    control: (String, Button, bool),
    enabled: bool,
) -> u16 {
    let (label, action, selected) = control;
    let width = label.chars().count() as u16 + 2;
    if area.height == 0 || area.width < width {
        return 0;
    }
    let area = Rect::new(area.x, area.y, width, 1);
    let style = if enabled {
        tint(app, STOCK)
    } else {
        tint(app, MUTED)
    };
    frame.render_widget(
        Line::styled(
            format!("[{label}]"),
            if selected {
                style.add_modifier(Modifier::REVERSED)
            } else {
                style
            },
        ),
        area,
    );
    if enabled {
        hits.buttons.push((area, action));
    }
    width + 1
}

fn prefix(area: Rect, cols: u16) -> Rect {
    let cols = cols.min(area.width);
    Rect::new(area.x + cols, area.y, area.width - cols, area.height)
}

fn tail(area: Rect, rows: u16) -> Rect {
    let rows = rows.min(area.height);
    Rect::new(area.x, area.y + rows, area.width, area.height - rows)
}

fn bounds(fan: &Fan) -> Option<(u32, u32)> {
    fan.min
        .zip(fan.max)
        .filter(|&(min, max)| min > 0 && max > min)
}

fn percent(fan: &Fan, rpm: u32) -> Option<f64> {
    let (min, max) = bounds(fan)?;
    Some(100.0 * f64::from(rpm.clamp(min, max) - min) / f64::from(max - min))
}

#[derive(Clone, Copy)]
struct Stroke {
    endpoints: [(f64, f64); 2],
    color: Color,
    dash: (usize, usize),
}

impl Shape for Stroke {
    fn draw(&self, painter: &mut Painter<'_, '_>) {
        let [(x0, y0), (x1, y1)] = self.endpoints;
        let (Some((a, b)), Some((c, d))) = (painter.get_point(x0, y0), painter.get_point(x1, y1))
        else {
            return;
        };
        let (period, ink) = self.dash;
        let (dx, dy) = (a.abs_diff(c), b.abs_diff(d));
        let steps = dx.max(dy);
        if steps == 0 {
            return;
        }
        for step in 0..=steps {
            let axis = if dx >= dy { a.min(c) } else { b.min(d) };
            if (axis + step) % period < ink {
                let offset = |diff| (step * diff + steps / 2) / steps;
                let x = if a <= c {
                    a + offset(dx)
                } else {
                    a - offset(dx)
                };
                let y = if b <= d {
                    b + offset(dy)
                } else {
                    b - offset(dy)
                };
                painter.paint(x, y, self.color);
            }
        }
    }
}

fn stock_demand(trips: &[Trip], temp: i32, profile: PowerProfile, limit: i32) -> u16 {
    let state = trips
        .iter()
        .filter(|trip| temp >= trip.temp_mc)
        .count()
        .min(10) as u8;
    thermal_permille(temp, state, profile, limit)
}

fn draw_stock(
    ctx: &mut Context<'_>,
    app: &App<'_>,
    profile: PowerProfile,
    limit: i32,
    stroke: (Color, (usize, usize)),
) {
    let trips = &app.hw.trips;
    let lead = match profile {
        PowerProfile::Performance => 0,
        PowerProfile::Balanced => 10_000,
        PowerProfile::LowPower => 4_000,
    };
    let cap_start = limit - lead;
    let mut breaks = vec![0, PLOT_MAX_MC];
    breaks.extend(
        trips
            .iter()
            .map(|trip| trip.temp_mc)
            .filter(|&t| t > 0 && t < PLOT_MAX_MC),
    );
    if lead != 0 {
        // First positive permille and every possible intersection with a base step.
        breaks.extend(
            std::iter::once(cap_start + lead / 1000)
                .chain((1..=10).map(|state| cap_start + state * lead / 10))
                .filter(|&t| t > 0 && t < PLOT_MAX_MC),
        );
    }
    breaks.sort_unstable();
    breaks.dedup();
    let demand = |t| stock_demand(trips, t, profile, limit);
    let draw = |ctx: &mut Context<'_>, (a, lo), (b, hi)| {
        ctx.draw(&Stroke {
            endpoints: [
                (f64::from(a), f64::from(lo) / 10.0),
                (f64::from(b), f64::from(hi) / 10.0),
            ],
            color: app.color(stroke.0),
            dash: stroke.1,
        });
    };
    for interval in breaks.windows(2) {
        let (a, b) = (interval[0], interval[1]);
        let (lo, hi, next) = (demand(a), demand(b - 1), demand(b));
        if lo != 0 && hi != 0 {
            draw(ctx, (a, lo), (b, hi));
        }
        if hi != 0 && next != 0 && hi != next {
            draw(ctx, (b, hi), (b, next));
        }
    }
}

fn draft_nodes(rule: &Profile, fans: &[Fan; 2]) -> Vec<(i32, [u32; 2])> {
    let mut nodes = Vec::new();
    match rule {
        Profile::Auto => return nodes,
        Profile::Fixed { rpm } => nodes.push((0, *rpm)),
        Profile::Curve { points } => {
            nodes.extend(
                points
                    .iter()
                    .map(|&[temp, a, b]| (temp as i32 * 1000, [a, b])),
            );
        }
    }
    if let Some(rpm) = targets_for(rule, 79_999, fans, false).0 {
        nodes.push((80_000, rpm));
    }
    if let Some(rpm) = targets_for(rule, 80_000, fans, false).0 {
        nodes.extend([(80_000, rpm), (PLOT_MAX_MC, rpm)]);
    }
    nodes
}

pub(super) fn curves(
    frame: &mut Frame<'_>,
    app: &App<'_>,
    hits: &mut HitMap,
    area: Rect,
    wide: bool,
) {
    let (chart, inspect) = if wide {
        let split = area.width.saturating_sub(30);
        (
            Rect {
                width: split,
                ..area
            },
            prefix(area, split),
        )
    } else {
        let split = area.height.saturating_sub(4);
        (
            Rect {
                height: split,
                ..area
            },
            tail(area, split),
        )
    };
    inspector(frame, app, hits, inspect, wide);

    let block = rounded(app, " Curves · nominal rising requests ", MUTED);
    let inner = block.inner(chart);
    frame.render_widget(block, chart);
    if inner.height < 7 || inner.width < 14 {
        return;
    }
    let area = Rect::new(inner.x + 5, inner.y + 1, inner.width - 5, inner.height - 5);
    let rule = app.rule();
    let raw = app.latest.hottest.as_ref().map(|&(_, temp)| temp);
    let plot = Plot { area };
    hits.plot = Some(plot);
    let fans = app
        .hw
        .fan_pair()
        .filter(|fans| fans.iter().all(|fan| bounds(fan).is_some()));
    let limit = app.hw.limit_mc.filter(|_| app.stock_supported);
    let comparison = app.comparison();
    let hovered = app.hover_temp.map(|temp| temp.clamp(0, PLOT_MAX_MC));
    let nodes = fans.map(|fans| draft_nodes(rule, fans)).unwrap_or_default();
    let canvas = Canvas::default()
        .marker(Marker::Braille)
        .x_bounds([0.0, f64::from(PLOT_MAX_MC)])
        .y_bounds([0.0, 100.0])
        .paint(|ctx| {
            for threshold in [75_000, 80_000] {
                ctx.draw(&Stroke {
                    endpoints: [(f64::from(threshold), 0.0), (f64::from(threshold), 100.0)],
                    color: app.color(MUTED),
                    dash: (6, 2),
                });
            }
            if let Some(temp) = raw.map(|temp| temp.clamp(0, PLOT_MAX_MC)) {
                ctx.draw(&Stroke {
                    endpoints: [(f64::from(temp), 0.0), (f64::from(temp), 100.0)],
                    color: app.color(TEMP),
                    dash: (5, 3),
                });
            }
            ctx.layer();
            if let Some(limit) = limit {
                draw_stock(ctx, app, PowerProfile::Performance, limit, (MUTED, (4, 1)));
                ctx.layer();
                if let Some(profile) = comparison {
                    draw_stock(ctx, app, profile, limit, (STOCK, (9, 5)));
                    ctx.layer();
                }
            }
            if let Some(fans) = fans {
                for fan in [1 - app.selected_fan, app.selected_fan] {
                    for pair in nodes.windows(2) {
                        let [(a, lo), (b, hi)] = [pair[0], pair[1]];
                        if let Some((y1, y2)) =
                            percent(&fans[fan], lo[fan]).zip(percent(&fans[fan], hi[fan]))
                        {
                            ctx.draw(&CanvasLine {
                                x1: f64::from(a),
                                y1,
                                x2: f64::from(b),
                                y2,
                                color: app.color(FAN_COLORS[fan]),
                            });
                        }
                    }
                }
            }
        });
    frame.render_widget(canvas, area);
    if let Some(temp) = hovered {
        cursor_column(frame, area, plot.cell(temp, 0.0).0, tint(app, STOCK));
    }
    if let Some(fans) = fans {
        draw_points(frame, app, hits, plot, rule, fans);
    }

    let aurora = match (limit, comparison) {
        (None, _) => "Stock unsupported   ".into(),
        (Some(_), None) => "Aurora: n/a   ".into(),
        (Some(_), Some(profile)) => format!("┄ Aurora · {profile}   "),
    };
    let legend = Line::from(vec![
        Span::styled(
            if limit.is_some() {
                "·· Kernel base   "
            } else {
                ""
            },
            tint(app, MUTED),
        ),
        Span::styled(aurora, tint(app, STOCK)),
        Span::styled("○ Fan 1   ", tint(app, F1)),
        Span::styled("◆ Fan 2", tint(app, F2)),
    ]);
    frame.render_widget(legend, row(inner, 0));
    frame.render_widget(
        Line::styled("100%", tint(app, MUTED)),
        Rect::new(inner.x, area.y, 5, 1),
    );
    frame.render_widget(
        Line::styled("0%", tint(app, MUTED)),
        Rect::new(inner.x, area.bottom() - 1, 5, 1),
    );
    let axis = Rect::new(area.x, area.bottom(), area.width, 1);
    axis_ends(frame, app, axis, "0°C".into(), "100°C");
    if area.width >= 28 {
        for temp in [20, 40, 60, 75, 80] {
            let x = plot.cell(temp * 1000, 0.0).0;
            frame.render_widget(
                Line::styled(temp.to_string(), tint(app, MUTED)),
                Rect::new(x.saturating_sub(1), axis.y, 2, 1),
            );
        }
    }
    frame.render_widget(
        Line::styled(
            "<75°C release · ≥80°C max · 0% = min RPM; blank = no request · per fan span",
            tint(app, MUTED),
        ),
        row(inner, inner.height - 3),
    );
    let active = app
        .latest
        .profile
        .map_or_else(|| "n/a".into(), |p| p.to_string());
    let actual = reading(&app.latest, 0).actual;
    let actual2 = reading(&app.latest, 1).actual;
    let hottest = app
        .latest
        .hottest
        .as_ref()
        .map_or("hottest", |(key, _)| key.as_str());
    frame.render_widget(
        Line::from(vec![
            Span::styled(
                format!("┆ Observed {hottest} {} · ", status_temp(raw)),
                tint(app, TEMP),
            ),
            Span::styled(
                format!(
                    "Actual {} / {} RPM · Active profile {active}",
                    value(actual),
                    value(actual2)
                ),
                tint(app, STOCK),
            ),
        ]),
        row(inner, inner.height - 2),
    );
    let detail = hovered.map_or_else(
        || {
            if matches!(rule, Profile::Auto) {
                "Draft: Auto · Aurora governs · Hover or h to inspect".into()
            } else {
                "Draft preview only · Hover or h to inspect".into()
            }
        },
        |temp| {
            let stock = limit.zip(comparison).zip(fans).map_or_else(
                || "n/a".into(),
                |((limit, profile), fans)| {
                    let demand = stock_demand(&app.hw.trips, temp, profile, limit);
                    if demand == 0 {
                        "no demand".into()
                    } else {
                        format!(
                            "{}/{} RPM",
                            value(rpm_for(&fans[0], demand)),
                            value(rpm_for(&fans[1], demand))
                        )
                    }
                },
            );
            let draft = match (rule, fans) {
                (Profile::Auto, _) => "Auto".into(),
                (_, None) => "n/a".into(),
                (_, Some(fans)) => match targets_for(rule, temp, fans, false) {
                    (Some([a, b]), hot) => format!("{a}/{b} RPM{}", if hot { " MAX" } else { "" }),
                    (None, _) => "Auto".into(),
                },
            };
            format!(
                "{} · Stock {stock} · Draft {draft}",
                status_temp(Some(temp))
            )
        },
    );
    frame.render_widget(
        Line::styled(detail, tint(app, STOCK)),
        row(inner, inner.height - 1),
    );
}

fn draw_points(
    frame: &mut Frame<'_>,
    app: &App<'_>,
    hits: &mut HitMap,
    plot: Plot,
    rule: &Profile,
    fans: &[Fan; 2],
) {
    let mut markers = Vec::new();
    let mut point = |temp, rpms: [u32; 2], knot| {
        for (fan, rpm) in rpms.into_iter().enumerate() {
            let Some(pct) = percent(&fans[fan], rpm) else {
                continue;
            };
            let (x, y) = plot.cell(temp, pct);
            let selected = knot == Some(app.knot) && fan == app.selected_fan;
            markers.push((x, y, fan, selected));
            if app.editable() && !app.confirm && app.exact.is_none() {
                if let Some(knot) = knot {
                    hits.knots.push(KnotHit { x, y, fan, knot });
                }
            }
        }
    };
    match rule {
        Profile::Curve { points } => {
            for (knot, &[temp, a, b]) in points.iter().enumerate() {
                point(temp as i32 * 1000, [a, b], Some(knot));
            }
        }
        Profile::Fixed { rpm } => point(0, *rpm, None),
        Profile::Auto => {}
    }
    // The overlap glyph keeps coincident F1/F2 points visible without moving hit targets.
    for &(x, y, fan, selected) in &markers {
        let mut style = tint(app, FAN_COLORS[fan]);
        let overlap = markers
            .iter()
            .any(|&(u, v, f, _)| (u, v) == (x, y) && f != fan);
        if !selected
            && markers
                .iter()
                .any(|&(u, v, _, focus)| (u, v) == (x, y) && focus)
        {
            continue;
        }
        if selected {
            style = style.add_modifier(Modifier::REVERSED);
        }
        frame.buffer_mut()[(x, y)]
            .set_symbol(if overlap { "◈" } else { FAN_MARKS[fan] })
            .set_style(style);
    }
}

fn inspector(frame: &mut Frame<'_>, app: &App<'_>, hits: &mut HitMap, area: Rect, wide: bool) {
    let scope = app.draft.scope;
    let all = scope == Scope::OneForAll;
    let enabled = app.editable() && !app.confirm && app.exact.is_none();
    let rule = app.rule();
    let profile = app.edit_profile.to_string();
    let link = app.link();
    let scope_button = |s: Scope| (s.to_string(), Button::Scope(s), s == scope);
    let mode_button = (rule.mode_name().into(), Button::Mode, false);
    let editing_profile = (profile.clone(), Button::Profile, false);
    let link_button = (format!("{} · b", link.label()), Button::Link, false);
    let slot = if all { "All" } else { profile.as_str() };
    let area = if wide {
        let block = rounded(app, " Draft inspector ", MUTED);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        inner
    } else {
        area
    };
    if wide {
        frame.render_widget(
            Line::styled("Fan rules · g", tint(app, MUTED)),
            row(area, 0),
        );
        switch(
            frame,
            app,
            hits,
            row(area, 1),
            scope_button(Scope::OneForAll),
            enabled,
        );
        switch(
            frame,
            app,
            hits,
            row(area, 2),
            scope_button(Scope::ByProfile),
            enabled,
        );
        if all {
            frame.render_widget(Line::from("All profiles"), row(area, 4));
        } else {
            frame.render_widget(
                Line::styled("Edit fan rule · p", tint(app, MUTED)),
                row(area, 3),
            );
            switch(frame, app, hits, row(area, 4), editing_profile, enabled);
        }
        frame.render_widget(Line::styled("Fan mode · m", tint(app, MUTED)), row(area, 5));
        switch(frame, app, hits, row(area, 6), mode_button, enabled);
        switch(frame, app, hits, row(area, 7), link_button, enabled);
    } else {
        let mut controls = row(area, 0);
        for control in [
            scope_button(Scope::OneForAll),
            scope_button(Scope::ByProfile),
            mode_button,
            link_button,
        ] {
            let used = switch(frame, app, hits, controls, control, enabled);
            controls = prefix(controls, used);
        }
        if all {
            frame.render_widget(Line::styled("All profiles", tint(app, MUTED)), controls);
        } else {
            switch(frame, app, hits, controls, editing_profile, enabled);
        }
    }

    let (rpms, detail) = match rule {
        Profile::Auto => (None, "Auto · Aurora governs".into()),
        Profile::Fixed { rpm } => (Some(*rpm), "Fixed pair".into()),
        Profile::Curve { points } => {
            points
                .get(app.knot)
                .map_or((None, "No point selected".into()), |&[t, a, b]| {
                    (
                        Some([a, b]),
                        format!("Point {}/{} · {t}°C", app.knot + 1, points.len()),
                    )
                })
        }
    };
    let typeable = app.editable()
        && !app.confirm
        && app.drag.is_none()
        && rpms.is_some()
        && fan_bounds(app).is_some();
    let mut type_controls = row(area, if wide { 13 } else { 3 });
    for (unit, shortcut) in [(RpmUnit::Rpm, 'r'), (RpmUnit::Percent, '%')] {
        let selected = app.exact.as_ref().is_some_and(|input| input.unit() == unit);
        let used = switch(
            frame,
            app,
            hits,
            type_controls,
            (
                format!("Type {} · {shortcut}", unit.label()),
                Button::TypeRpm(unit),
                selected,
            ),
            typeable,
        );
        type_controls = prefix(type_controls, used);
    }
    let label_row = if wide { 8 } else { 2 };
    let desc = format!("Your override · {slot}");
    let detail = app.drag.as_ref().map_or(detail, |drag| drag.description());
    let add_point = "Add point · i";
    let show_add_point = matches!(rule, Profile::Curve { .. }) && app.drag.is_none();
    if wide {
        frame.render_widget(Line::styled(desc, tint(app, STOCK)), row(area, label_row));
        if show_add_point {
            switch(
                frame,
                app,
                hits,
                row(area, 14),
                (add_point.into(), Button::AddPoint, false),
                enabled,
            );
        }
        let detail_row = if show_add_point { 15 } else { 14 };
        frame.render_widget(
            Paragraph::new(detail).wrap(Wrap { trim: true }),
            Rect {
                height: area.height.saturating_sub(detail_row).min(3),
                ..tail(area, detail_row)
            },
        );
    } else {
        let detail_area = row(area, label_row);
        let text_width = if show_add_point {
            let reserved = add_point.chars().count() as u16 + 2;
            let start = detail_area.width.saturating_sub(reserved);
            switch(
                frame,
                app,
                hits,
                prefix(detail_area, start),
                (add_point.into(), Button::AddPoint, false),
                enabled,
            );
            start.saturating_sub(1)
        } else {
            detail_area.width
        };
        frame.render_widget(
            Line::from(format!("{desc} · {detail}")),
            Rect {
                width: text_width,
                ..detail_area
            },
        );
    }
    if let (Some(rpms), Some(fans)) = (rpms, app.hw.fan_pair()) {
        let half = area.width / 2;
        for (fan, (rpm, hw)) in rpms.into_iter().zip(fans).enumerate() {
            let Some(pct) = percent(hw, rpm) else {
                continue;
            };
            let label = format!("{} F{} {rpm} RPM", FAN_MARKS[fan], fan + 1);
            let (label_area, slider) = if wide {
                let y = 9 + fan as u16 * 2;
                (row(area, y), row(area, y + 1))
            } else {
                let col = if fan == 0 {
                    Rect {
                        width: half,
                        ..area
                    }
                } else {
                    prefix(area, half)
                };
                (row(col, 1), row(prefix(col, 16), 1))
            };
            let mut style = tint(app, FAN_COLORS[fan]);
            if app.selected_fan == fan {
                style = style.add_modifier(Modifier::BOLD);
            }
            frame.render_widget(Line::styled(label, style), label_area);
            if slider.width >= 2 && slider.height != 0 {
                let marker = ((pct / 100.0) * f64::from(slider.width - 1)).round() as usize;
                let track = format!(
                    "{}{}{}",
                    "─".repeat(marker),
                    FAN_MARKS[fan],
                    "─".repeat(usize::from(slider.width) - marker - 1)
                );
                frame.render_widget(Line::styled(track, style), slider);
                if enabled {
                    hits.sliders[fan] = Some(slider);
                }
            }
        }
    }
}

#[derive(Default)]
struct Trace {
    runs: Vec<Vec<(f64, f64)>>,
    open: bool,
    extent: Option<(f64, f64)>,
}

impl Trace {
    fn push(&mut self, time: f64, value: Option<f64>, gap: bool) {
        let Some(value) = value else {
            self.open = false;
            return;
        };
        if !self.open || gap {
            self.runs.push(Vec::new());
        }
        self.open = true;
        self.runs.last_mut().unwrap().push((time, value));
        self.extent = Some(
            self.extent
                .map_or((value, value), |(lo, hi)| (lo.min(value), hi.max(value))),
        );
    }

    fn datasets(&self, color: Color, dotted: bool) -> impl Iterator<Item = Dataset<'_>> {
        self.runs.iter().map(move |run| {
            let dataset = Dataset::default()
                .data(run)
                .style(Style::default().fg(color));
            if dotted {
                dataset.marker(Marker::Dot).graph_type(GraphType::Scatter)
            } else {
                dataset.marker(Marker::Braille).graph_type(GraphType::Line)
            }
        })
    }
}

fn values(sample: &Snapshot) -> [Option<f64>; 6] {
    let [a, b] = [reading(sample, 0), reading(sample, 1)];
    [
        sample.hottest.as_ref().map(|(_, t)| f64::from(*t) / 1000.0),
        sample.t_cmb.map(|t| f64::from(t) / 1000.0),
        a.actual.map(f64::from),
        b.actual.map(f64::from),
        a.target.map(f64::from),
        b.target.map(f64::from),
    ]
}

fn value<T: ToString>(value: Option<T>) -> String {
    value.map_or_else(|| "n/a".into(), |value| value.to_string())
}

fn chart_column(area: Rect, fraction: f64) -> u16 {
    area.x + (fraction.clamp(0.0, 1.0) * f64::from(area.width.saturating_sub(1))).round() as u16
}

fn cursor_column(frame: &mut Frame<'_>, area: Rect, x: u16, style: Style) {
    for y in area.y..area.bottom() {
        let cell = &mut frame.buffer_mut()[(x, y)];
        if cell.symbol() == " " {
            cell.set_symbol("┆").set_style(style);
        } else {
            cell.set_style(Style::default().add_modifier(Modifier::REVERSED));
        }
    }
}
fn axis_ends(frame: &mut Frame<'_>, app: &App<'_>, area: Rect, left: String, right: &str) {
    frame.render_widget(Line::styled(left, tint(app, MUTED)), area);
    frame.render_widget(
        Line::styled(right, tint(app, MUTED)).alignment(Alignment::Right),
        area,
    );
}

fn chart_area(
    frame: &mut Frame<'_>,
    app: &App<'_>,
    area: Rect,
    title: Line<'static>,
    [lo, hi]: [f64; 2],
) -> Rect {
    let block = rounded(app, title, MUTED);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let plot = prefix(inner, 6);
    if inner.height > 0 {
        frame.render_widget(
            Line::styled(format!("{hi:.0}"), tint(app, MUTED)),
            row(inner, 0),
        );
        if inner.height > 1 {
            frame.render_widget(
                Line::styled(format!("{lo:.0}"), tint(app, MUTED)),
                row(inner, inner.height - 1),
            );
        }
    }
    plot
}

pub(super) fn timelines(frame: &mut Frame<'_>, app: &App<'_>, hits: &mut HitMap, area: Rect) {
    let history = app.tab == Tab::History;
    let duration = Duration::from_secs(WINDOWS[if history { app.range } else { 0 }]);
    let window = duration.as_secs_f64();
    let newest = app.history.back().map_or(Duration::ZERO, |(time, _)| *time);
    let visible = app
        .history
        .partition_point(|(time, _)| newest.saturating_sub(*time) > duration);
    let elapsed = |at| -newest.saturating_sub(at).as_secs_f64();
    let mut traces: [Trace; 6] = std::array::from_fn(|_| Trace::default());
    let mut previous = None;
    let mut selected: Option<(Duration, Duration, &Snapshot)> = None;
    let cursor = if history { app.cursor } else { None };
    for (time, sample) in app.history.iter().skip(visible) {
        let gap = previous.is_some_and(|prev| time.saturating_sub(prev) > GAP);
        for (trace, value) in traces.iter_mut().zip(values(sample)) {
            trace.push(elapsed(*time), value, gap);
        }
        previous = Some(*time);
        if let Some(cursor) = cursor {
            let distance = time.abs_diff(cursor);
            if selected.is_none_or(|(best, ..)| distance <= best) {
                selected = Some((distance, *time, sample));
            }
        }
    }
    let latest = values(&app.latest);
    let style = |color, highlight| {
        let style = tint(app, color);
        if history && app.highlight == Some(highlight) {
            style.add_modifier(Modifier::REVERSED)
        } else {
            style
        }
    };
    let stat = |i: usize, precision: usize| {
        let now = latest[i].map_or_else(|| "n/a".into(), |v| format!("{v:.precision$}"));
        match traces[i].extent {
            Some((lo, hi)) => format!("{now} [{lo:.precision$}–{hi:.precision$}]"),
            None => now,
        }
    };
    if history {
        let mut selector = row(area, 0);
        frame.render_widget(Line::styled("History range · ", tint(app, MUTED)), selector);
        selector = prefix(selector, 16);
        for (i, secs) in WINDOWS.into_iter().enumerate() {
            let used = switch(
                frame,
                app,
                hits,
                selector,
                (format!("{}m", secs / 60), Button::Range(i), app.range == i),
                true,
            );
            selector = prefix(selector, used);
        }
    }
    let header = u16::from(history);
    if area.height < header + 8 {
        return;
    }
    let plots = tail(area, header);
    let charts_height = plots.height - 2;
    let split = charts_height / 2;
    let temp_rect = Rect {
        height: split,
        ..plots
    };
    let rpm_rect = Rect {
        height: charts_height - split,
        ..tail(plots, split)
    };
    let [temp_lo, temp_hi] = traces[..2].iter().filter_map(|t| t.extent).fold(
        [70.0_f64, 85.0_f64],
        |[lo, hi], (a, b)| {
            [
                lo.min((a / 5.0).floor() * 5.0),
                hi.max((b / 5.0).ceil() * 5.0),
            ]
        },
    );
    let largest = traces[2..]
        .iter()
        .filter_map(|t| t.extent.map(|(_, hi)| hi))
        .chain(app.hw.fans.iter().filter_map(|fan| fan.max.map(f64::from)))
        .fold(1000.0_f64, f64::max);
    let rpm_hi = (largest / 1000.0).ceil() * 1000.0;
    let active_state = format!(
        "{}/{}",
        value(app.latest.state),
        value(app.latest.state_max)
    );
    let temp_title = Line::from(vec![
        Span::styled(" °C · ", tint(app, TEMP)),
        Span::styled(format!("Hottest {} ", stat(0, 1)), style(TEMP, 0)),
        Span::styled(format!("· TCMb {} ", stat(1, 1)), tint(app, STOCK)),
        Span::styled(format!("· state {active_state} "), tint(app, MUTED)),
    ]);
    let rpm_title = Line::from(vec![
        Span::styled(" RPM · ", tint(app, MUTED)),
        Span::styled(format!("○ F1 {} ", stat(2, 0)), style(F1, 1)),
        Span::styled(format!("◆ F2 {} ", stat(3, 0)), style(F2, 2)),
        Span::styled("· actual / dotted target ", tint(app, MUTED)),
    ]);
    let temp_plot = chart_area(frame, app, temp_rect, temp_title, [temp_lo, temp_hi]);
    let rpm_plot = chart_area(frame, app, rpm_rect, rpm_title, [0.0, rpm_hi]);
    if temp_plot.is_empty() || rpm_plot.is_empty() {
        return;
    }
    if history {
        hits.history = [Some(temp_plot), Some(rpm_plot)];
    }
    let threshold = |y| {
        (0..temp_plot.width)
            .step_by(3)
            .map(|x| {
                (
                    window
                        * (f64::from(x) / f64::from(temp_plot.width.saturating_sub(1).max(1))
                            - 1.0),
                    y,
                )
            })
            .collect::<Vec<_>>()
    };
    let (hold, max) = (threshold(75.0), threshold(80.0));
    let mut temperature: Vec<_> = [&hold, &max]
        .into_iter()
        .map(|data| {
            Dataset::default()
                .data(data)
                .marker(Marker::Dot)
                .style(tint(app, MUTED))
                .graph_type(GraphType::Scatter)
        })
        .collect();
    temperature.extend(traces[1].datasets(app.color(STOCK), true));
    temperature.extend(traces[0].datasets(app.color(TEMP), false));
    let mut speed: Vec<_> = [4, 5]
        .into_iter()
        .flat_map(|i| traces[i].datasets(app.color(FAN_COLORS[i - 4]), true))
        .collect();
    let order = if app.highlight == Some(1) && history {
        [1, 0]
    } else {
        [0, 1]
    };
    for fan in order {
        speed.extend(traces[fan + 2].datasets(app.color(FAN_COLORS[fan]), false));
    }
    let chart = |series, range| {
        Chart::new(series)
            .x_axis(Axis::default().bounds([-window, 0.0]))
            .y_axis(Axis::default().bounds(range))
            .legend_position(None)
    };
    frame.render_widget(chart(temperature, [temp_lo, temp_hi]), temp_plot);
    frame.render_widget(chart(speed, [0.0, rpm_hi]), rpm_plot);
    if let Some((_, time, _)) = selected {
        let fraction = 1.0 + elapsed(time) / window;
        for plot in [temp_plot, rpm_plot] {
            cursor_column(frame, plot, chart_column(plot, fraction), tint(app, STOCK));
        }
    }
    let axis = Rect::new(temp_plot.x, plots.y + charts_height, temp_plot.width, 1);
    axis_ends(
        frame,
        app,
        axis,
        format!("−{} min", duration.as_secs() / 60),
        "Now",
    );
    frame.render_widget(
        Line::styled("<75°C release · ≥80°C max", tint(app, MUTED)).centered(),
        axis,
    );
    let (ago, sample) = selected.map_or(("Now".into(), &app.latest), |(_, t, sample)| {
        (
            if t == newest {
                "Now".into()
            } else {
                format!("{:.1}s", elapsed(t))
            },
            sample,
        )
    });
    let hottest = sample.hottest.as_ref().map_or("Hottest", |(key, _)| key);
    let temperature = status_temp(sample.hottest.as_ref().map(|(_, t)| *t));
    let cmb = status_temp(sample.t_cmb);
    let profile = value(sample.profile);
    let [a, b] = [reading(sample, 0), reading(sample, 1)];
    frame.render_widget(
        Line::from(vec![
            Span::styled(
                format!("{ago} · {hottest} {temperature} · TCMb {cmb} · {profile} "),
                tint(app, STOCK),
            ),
            Span::styled(
                format!("· F1 {}/{} ", value(a.actual), value(a.target)),
                tint(app, F1),
            ),
            Span::styled(
                format!("· F2 {}/{} RPM", value(b.actual), value(b.target)),
                tint(app, F2),
            ),
        ]),
        row(plots, charts_height + 1),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hardware::{FanReading, fixture::Fixture, sample};
    use crate::profiles::Profiles;
    use crate::ui::render;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;

    fn draw(app: &App<'_>, width: u16, height: u16) -> (Terminal<TestBackend>, HitMap) {
        let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
        let mut hits = HitMap::default();
        term.draw(|frame| hits = render(frame, app)).unwrap();
        (term, hits)
    }

    fn lines(buffer: &Buffer) -> String {
        buffer
            .content
            .chunks(usize::from(buffer.area.width))
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn curves_show_draft_minimum_gap_and_maxima_at_both_layout_sizes() {
        let fixture = Fixture::new();
        let hw = fixture.discover();
        let profiles = Profiles {
            shared: Profile::Curve {
                points: vec![[55, 1350, 3200], [65, 2200, 4300], [75, 3800, 5000]],
            },
            ..Profiles::default()
        };
        let mut app = App::new(&hw, sample(&hw), Ok(profiles), false, false);
        app.tab = Tab::Curves;
        app.hover_temp = Some(80_000);
        for (width, height) in [(120, 40), (80, 24)] {
            let (term, hits) = draw(&app, width, height);
            let buf = term.backend().buffer();
            let plot = hits.plot.unwrap();
            let f1 = hits
                .knots
                .iter()
                .find(|hit| hit.knot == 0 && hit.fan == 0)
                .unwrap();
            let f2 = hits
                .knots
                .iter()
                .find(|hit| hit.knot == 0 && hit.fan == 1)
                .unwrap();
            let selected = &buf[(f1.x, f1.y)];
            assert_eq!(f1.y, plot.area.bottom() - 1);
            assert_eq!(selected.symbol(), "○");
            assert!(selected.modifier.contains(Modifier::REVERSED));
            assert_eq!(buf[(f2.x, f2.y)].symbol(), "◆");
            assert_eq!(buf[plot.cell(48_000, 0.0)].symbol(), " ");
            assert_eq!(plot.temp(plot.area.x), 0);
            assert_eq!(plot.temp(plot.area.right() - 1), PLOT_MAX_MC);
            assert_eq!(buf[plot.cell(25_000, 0.0)].symbol(), " ");
            let text = lines(buf);
            assert!(text.contains("Draft 5349/5777 RPM MAX"), "{text}");
            assert!(text.contains("0% = min RPM; blank = no request"), "{text}");
            assert!(hits.sliders.iter().all(Option::is_some));
            assert!(
                hits.buttons
                    .iter()
                    .any(|&(_, action)| action == Button::Scope(Scope::ByProfile))
            );
            assert!(
                hits.buttons
                    .iter()
                    .all(|&(_, action)| action != Button::Profile)
            );
        }
    }

    #[test]
    fn monochrome_history_preserves_missing_readings_and_time_gaps() {
        let fixture = Fixture::new();
        let hw = fixture.discover();
        let mut app = App::new(&hw, sample(&hw), Ok(Profiles::default()), false, true);
        for t in [0, 1, 2, 3, 4, 5, 6, 7, 30, 31, 32, 60] {
            let mut snapshot = app.latest.clone();
            snapshot.fans = vec![
                FanReading {
                    actual: (!(3..=5).contains(&t)).then_some(2400),
                    target: None,
                },
                FanReading {
                    actual: (t == 60).then_some(2200),
                    target: None,
                },
            ];
            app.record(Duration::from_secs(t), snapshot);
        }
        app.tab = Tab::History;
        app.cursor = Some(Duration::from_secs(31));
        app.highlight = Some(2);
        let (term, hits) = draw(&app, 120, 40);
        let buf = term.backend().buffer();
        let [Some(temp), Some(rpm)] = hits.history else {
            panic!("both chart hit areas are required")
        };
        assert_eq!((temp.x, temp.width), (rpm.x, rpm.width));
        for seconds in [4.0, 19.0] {
            let x = chart_column(rpm, seconds / 60.0);
            assert!((rpm.y..rpm.bottom()).all(|y| buf[(x, y)].symbol() == " "));
        }
        for plot in [temp, rpm] {
            let x = chart_column(plot, 31.0 / 60.0);
            assert!((plot.y..plot.bottom()).all(|y| {
                let cell = &buf[(x, y)];
                cell.symbol() == "┆" || cell.modifier.contains(Modifier::REVERSED)
            }));
        }
        let text = lines(buf);
        assert!(
            text.contains("-29.0s") && text.contains("F1 2400/n/a"),
            "{text}"
        );
        assert!(
            buf.content
                .iter()
                .any(|cell| cell.symbol() == "◆" && cell.modifier.contains(Modifier::REVERSED))
        );
        assert!(
            buf.content
                .iter()
                .all(|cell| cell.fg == Color::Reset && cell.bg == Color::Reset)
        );
    }
}
