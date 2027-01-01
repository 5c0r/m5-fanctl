mod charts;
mod editor;

use std::collections::VecDeque;
use std::io::{self, IsTerminal};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crossterm::{
    event::{
        self, DisableFocusChange, DisableMouseCapture, EnableFocusChange, EnableMouseCapture,
        Event, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute,
};
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Gauge, Paragraph, Wrap},
};

use crate::control::{ControlView, Controller, SignalFlag, boottime, finish_session as finish};
use crate::hardware::{FanReading, Hardware, Snapshot, sample};
use crate::policy::{PowerProfile, targets_for};
use crate::profiles::{self, Profile, Profiles, Scope};
use crate::rpm_edit::{LinkMode, RpmUnit};
use editor::{Drag, ExactInput, handle_event};

const F1: Color = Color::Cyan;
const F2: Color = Color::LightMagenta;
const TEMP: Color = Color::Yellow;
const STOCK: Color = Color::White;
const MUTED: Color = Color::DarkGray;
const ERROR: Color = Color::LightRed;
const TICK: Duration = Duration::from_secs(1);
const FRAME: Duration = Duration::from_millis(34);
const POLL: Duration = Duration::from_millis(100);
const PLOT_MAX_MC: i32 = 100_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Tab {
    Live,
    Curves,
    History,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Action {
    None,
    Save,
    Arm,
    Release,
    Quit,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Button {
    Tab(Tab),
    Range(usize),
    Card(usize),
    Undo,
    Save,
    Apply,
    Auto,
    Quit,
    Scope(Scope),
    Mode,
    AddPoint,
    Profile,
    Link,
    TypeRpm(RpmUnit),
}

#[derive(Clone, Copy, Debug)]
struct Plot {
    area: Rect,
}

impl Plot {
    fn cell(self, temp: i32, pct: f64) -> (u16, u16) {
        let x = f64::from(temp) / f64::from(PLOT_MAX_MC);
        let y = 1.0 - pct / 100.0;
        (
            self.area.x
                + (x.clamp(0.0, 1.0) * f64::from(self.area.width.saturating_sub(1))).round() as u16,
            self.area.y
                + (y.clamp(0.0, 1.0) * f64::from(self.area.height.saturating_sub(1))).round()
                    as u16,
        )
    }

    fn temp(self, column: u16) -> i32 {
        let f = f64::from(
            column
                .saturating_sub(self.area.x)
                .min(self.area.width.saturating_sub(1)),
        ) / f64::from(self.area.width.saturating_sub(1).max(1));
        (f * f64::from(PLOT_MAX_MC)).round() as i32
    }

    fn pct(self, row: u16) -> f64 {
        let f = f64::from(
            row.saturating_sub(self.area.y)
                .min(self.area.height.saturating_sub(1)),
        ) / f64::from(self.area.height.saturating_sub(1).max(1));
        (1.0 - f) * 100.0
    }
}

struct KnotHit {
    x: u16,
    y: u16,
    fan: usize,
    knot: usize,
}

#[derive(Default)]
struct HitMap {
    buttons: Vec<(Rect, Button)>,
    plot: Option<Plot>,
    knots: Vec<KnotHit>,
    sliders: [Option<Rect>; 2],
    history: [Option<Rect>; 2],
    editing: bool,
}

struct App<'a> {
    hw: &'a Hardware,
    latest: Snapshot,
    history: VecDeque<(Duration, Snapshot)>,
    draft: Profiles,
    saved: Profiles,
    config_error: Option<String>,
    stock_supported: bool,
    view: ControlView,
    control: bool,
    tab: Tab,
    edit_profile: PowerProfile,
    selected_fan: usize,
    knot: usize,
    links: [LinkMode; 4],
    undo: [VecDeque<Profile>; 4],
    drag: Option<Drag>,
    exact: Option<ExactInput>,
    confirm: bool,
    help: Option<String>,
    hover_temp: Option<i32>,
    inspect_curve: bool,
    range: usize,
    cursor: Option<Duration>,
    highlight: Option<usize>,
    mono: bool,
}

impl<'a> App<'a> {
    fn new(
        hw: &'a Hardware,
        latest: Snapshot,
        rules: io::Result<Profiles>,
        control: bool,
        mono: bool,
    ) -> Self {
        let (saved, config_error) = match rules {
            Ok(rules) => (rules, None),
            Err(err) => (Profiles::default(), Some(err.to_string())),
        };
        Self {
            hw,
            edit_profile: latest.profile.unwrap_or(PowerProfile::Balanced),
            latest,
            history: VecDeque::with_capacity(600),
            draft: saved.clone(),
            saved,
            config_error,
            stock_supported: hw.positive_eligible(),
            view: passive_view(control),
            control,
            tab: if control { Tab::Curves } else { Tab::Live },
            selected_fan: 0,
            knot: 0,
            links: [LinkMode::Independent; 4],
            undo: std::array::from_fn(|_| VecDeque::new()),
            drag: None,
            exact: None,
            confirm: false,
            help: None,
            hover_temp: None,
            inspect_curve: false,
            range: 0,
            cursor: None,
            highlight: None,
            mono,
        }
    }

    fn record(&mut self, now: Duration, snapshot: Snapshot) {
        if self.history.len() == 600 {
            self.history.pop_front();
        }
        self.latest = snapshot;
        self.history.push_back((now, self.latest.clone()));
    }

    fn slot(&self) -> usize {
        match (self.draft.scope, self.edit_profile) {
            (Scope::OneForAll, _) => 0,
            (_, PowerProfile::LowPower) => 1,
            (_, PowerProfile::Balanced) => 2,
            (_, PowerProfile::Performance) => 3,
        }
    }

    fn link(&self) -> LinkMode {
        self.links[self.slot()]
    }

    fn comparison(&self) -> Option<PowerProfile> {
        match self.draft.scope {
            Scope::OneForAll => self.latest.profile,
            Scope::ByProfile => Some(self.edit_profile),
        }
    }

    fn rule(&self) -> &Profile {
        match &self.drag {
            Some(drag) => &drag.preview,
            None => self.draft.rule_for(self.edit_profile),
        }
    }

    fn editable(&self) -> bool {
        !self.view.armed
    }
    fn color(&self, color: Color) -> Color {
        if self.mono { Color::Reset } else { color }
    }
}

fn passive_view(control: bool) -> ControlView {
    ControlView {
        armed: false,
        state: if control { "DISARMED" } else { "PREVIEW" },
        requested: [None; 2],
        renew_in: None,
        fault: None,
    }
}

fn status_temp(t: Option<i32>) -> String {
    t.map_or_else(|| "n/a".into(), crate::deg)
}

fn reading(snapshot: &Snapshot, fan: usize) -> FanReading {
    snapshot.fans.get(fan).copied().unwrap_or_default()
}

fn hottest(snapshot: &Snapshot) -> String {
    snapshot.hottest.as_ref().map_or_else(
        || "n/a".into(),
        |(key, value)| format!("{} {key}", crate::deg(*value)),
    )
}

fn sub(area: Rect, offset: u16, height: u16) -> Rect {
    let offset = offset.min(area.height);
    Rect::new(
        area.x,
        area.y + offset,
        area.width,
        height.min(area.height - offset),
    )
}

fn rounded(app: &App<'_>, title: impl Into<Line<'static>>, color: Color) -> Block<'static> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(app.color(color)))
        .title(title)
}

fn render(frame: &mut Frame<'_>, app: &App<'_>) -> HitMap {
    let area = frame.area();
    let mut hits = HitMap::default();
    let small = area.width < 80 || area.height < 24;
    let wide = area.width >= 110 && area.height >= 32;
    hits.editing = !small;
    let rows = Layout::vertical([
        Constraint::Length(if area.height < 8 { 1 } else { 3 }),
        Constraint::Length(if wide {
            7
        } else if area.height < 8 {
            2
        } else {
            3
        }),
        Constraint::Length(u16::from(!small)),
        Constraint::Min(0),
        Constraint::Length(if area.height < 10 {
            1
        } else if app.confirm || app.view.fault.is_some() {
            4
        } else {
            2
        }),
        Constraint::Length(1),
    ])
    .split(area);
    header(frame, app, rows[0], wide);
    metrics(frame, app, &mut hits, rows[1], wide, small);
    if small {
        frame.render_widget(
            Paragraph::new("Resize to at least 80×24 to use charts or edit. Monitoring continues.")
                .wrap(Wrap { trim: true }),
            rows[3],
        );
    } else {
        buttons(
            frame,
            app,
            &mut hits,
            rows[2],
            &[
                (" Live ", Button::Tab(Tab::Live)),
                (" Curves ", Button::Tab(Tab::Curves)),
                (" History ", Button::Tab(Tab::History)),
            ],
        );
        match app.tab {
            Tab::Curves => charts::curves(frame, app, &mut hits, rows[3], wide),
            Tab::Live | Tab::History => charts::timelines(frame, app, &mut hits, rows[3]),
        }
    }
    notes(frame, app, rows[4]);
    if small {
        buttons(
            frame,
            app,
            &mut hits,
            rows[5],
            &[(" Auto [a] ", Button::Auto), (" Quit [q] ", Button::Quit)],
        );
    } else {
        buttons(
            frame,
            app,
            &mut hits,
            rows[5],
            &[
                (" Undo [u] ", Button::Undo),
                (" Save [s] ", Button::Save),
                (" Apply [Enter] ", Button::Apply),
                (" Auto [a] ", Button::Auto),
                (" Quit [q] ", Button::Quit),
            ],
        );
    }
    hits
}

fn header(frame: &mut Frame<'_>, app: &App<'_>, area: Rect, wide: bool) {
    let profile = crate::optional(app.latest.profile);
    let dirty = if app.draft != app.saved {
        " · UNSAVED"
    } else {
        ""
    };
    let state_color = if app.view.fault.is_some() {
        ERROR
    } else if app.view.armed {
        TEMP
    } else {
        STOCK
    };
    let renew = app.view.renew_in.map_or_else(String::new, |d| {
        format!(
            " · renew in {}s",
            d.as_secs() + u64::from(d.subsec_nanos() > 0)
        )
    });
    let state = format!("{}{}", app.view.state, renew);
    if area.height == 1 {
        frame.render_widget(
            Paragraph::new(format!("{state} · {profile}{dirty}"))
                .style(Style::new().fg(app.color(state_color)).bold()),
            area,
        );
        return;
    }
    let first = if wide {
        format!("M5 FANCTL / CURVE STUDIO     Active power profile: {profile}")
    } else {
        "M5 FANCTL / CURVE STUDIO".into()
    };
    frame.render_widget(
        Paragraph::new(first).style(Style::new().bold()),
        sub(area, 0, 1),
    );
    let mut line = Line::from(vec![Span::styled(
        state,
        Style::new()
            .fg(app.color(state_color))
            .add_modifier(Modifier::BOLD | Modifier::REVERSED),
    )]);
    line.push_span(if wide {
        "  ".to_owned()
    } else {
        format!("  Active power profile: {profile}")
    });
    frame.render_widget(Paragraph::new(line), sub(area, 1, 1));
    frame.render_widget(
        Paragraph::new(format!(
            "Fan rules: {} · Fan mode: {}{dirty}",
            app.draft.scope,
            app.rule().mode_name()
        )),
        sub(area, 2, 1),
    );
}

fn recent_bars(
    app: &App<'_>,
    input: impl Fn(&Snapshot) -> Option<u32>,
    max: u32,
    width: u16,
) -> String {
    let Some((newest, _)) = app.history.back() else {
        return String::new();
    };
    const BARS: [char; 9] = ['▁', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let columns = usize::from(width).min(60);
    let mut line = vec![' '; columns];
    for (time, s) in app.history.iter().rev() {
        let age = newest.saturating_sub(*time).as_secs() as usize;
        if age >= 60 {
            break;
        }
        if age < columns {
            if let Some(value) = input(s) {
                line[columns - age - 1] =
                    BARS[(u64::from(value.min(max)) * 8 / u64::from(max.max(1))) as usize];
            }
        }
    }
    line.into_iter().collect()
}

fn metrics(
    frame: &mut Frame<'_>,
    app: &App<'_>,
    hits: &mut HitMap,
    area: Rect,
    wide: bool,
    small: bool,
) {
    let t = &app.latest;
    if !wide {
        let mut lines = vec![Line::styled(
            format!(
                "Hottest {} · TCMb {} · kernel state {}/{}",
                hottest(t),
                status_temp(t.t_cmb),
                crate::optional(t.state),
                crate::optional(t.state_max)
            ),
            Style::new().fg(app.color(TEMP)),
        )];
        for (i, color) in [F1, F2].into_iter().enumerate() {
            let read = reading(t, i);
            let values = format!(
                "Fan {}: {} RPM actual · {} target · {} request",
                i + 1,
                crate::optional(read.actual),
                crate::optional(read.target),
                crate::optional(app.view.requested[i])
            );
            let values = if small {
                values
            } else {
                let (min, max) = app.hw.fans.get(i).map_or((None, None), |f| (f.min, f.max));
                format!(
                    "{values} · {}–{} RPM",
                    crate::optional(min),
                    crate::optional(max)
                )
            };
            lines.push(Line::styled(values, Style::new().fg(app.color(color))));
        }
        if area.height == 2 {
            lines.truncate(1);
            lines.push(Line::from(format!(
                "Fan 1: {} RPM · Fan 2: {} RPM",
                crate::optional(reading(t, 0).actual),
                crate::optional(reading(t, 1).actual)
            )));
        }
        frame.render_widget(Paragraph::new(lines), area);
        return;
    }
    let cards = Layout::horizontal([Constraint::Fill(1); 3])
        .spacing(1)
        .split(area);
    for (i, (color, title)) in [(TEMP, "Raw temperatures"), (F1, "Fan 1"), (F2, "Fan 2")]
        .into_iter()
        .enumerate()
    {
        let panel = rounded(app, format!(" {title} · 60 s "), color);
        let inner = panel.inner(cards[i]);
        frame.render_widget(panel, cards[i]);
        hits.buttons.push((cards[i], Button::Card(i)));
        let color = app.color(color);
        let (value, second, third, spark) = if i == 0 {
            (
                hottest(t),
                format!("TCMb {}", status_temp(t.t_cmb)),
                format!(
                    "Kernel state {}/{}",
                    crate::optional(t.state),
                    crate::optional(t.state_max)
                ),
                recent_bars(
                    app,
                    |s| s.hottest.as_ref().map(|(_, m)| (*m).max(0) as u32),
                    100_000,
                    inner.width,
                ),
            )
        } else {
            let j = i - 1;
            let read = reading(t, j);
            let (min, max) = app.hw.fans.get(j).map_or((None, None), |f| (f.min, f.max));
            let ratio = read
                .actual
                .zip(max)
                .filter(|(_, max)| *max > 0)
                .map(|(rpm, max)| f64::from(rpm) / f64::from(max));
            if let Some(ratio) = ratio {
                frame.render_widget(
                    Gauge::default()
                        .gauge_style(Style::new().fg(color))
                        .ratio(ratio.clamp(0.0, 1.0))
                        .label(format!("{:.0}% of max", ratio * 100.0)),
                    sub(inner, 4, 1),
                );
            }
            (
                format!("{} RPM actual", crate::optional(read.actual)),
                format!(
                    "Target {} · Request {} RPM",
                    crate::optional(read.target),
                    crate::optional(app.view.requested[j])
                ),
                format!(
                    "Min {} · Max {} RPM",
                    crate::optional(min),
                    crate::optional(max)
                ),
                recent_bars(
                    app,
                    |s| reading(s, j).actual,
                    max.unwrap_or(6000),
                    inner.width,
                ),
            )
        };
        frame.render_widget(
            Paragraph::new(vec![
                Line::styled(value, Style::new().fg(color).bold()),
                Line::from(second),
                Line::from(third),
                Line::styled(spark, Style::new().fg(color)),
            ]),
            sub(inner, 0, 4),
        );
    }
}

fn buttons(
    frame: &mut Frame<'_>,
    app: &App<'_>,
    hits: &mut HitMap,
    area: Rect,
    items: &[(&str, Button)],
) {
    let mut x = area.x;
    for &(label, button) in items {
        let width = label.chars().count() as u16;
        if x >= area.right() || area.height == 0 {
            break;
        }
        let rect = Rect::new(x, area.y, width.min(area.right() - x), 1);
        let chosen = matches!(button, Button::Tab(tab) if tab == app.tab);
        let modal_disabled = app.exact.is_some() && !matches!(button, Button::Auto | Button::Quit);
        let muted = modal_disabled
            || matches!(button, Button::Apply | Button::Save)
                && (!app.control || app.view.armed || app.config_error.is_some());
        let color = if matches!(button, Button::Auto) {
            TEMP
        } else if muted {
            MUTED
        } else {
            STOCK
        };
        let mut style = Style::new().fg(app.color(color));
        if chosen {
            style = style.add_modifier(Modifier::BOLD | Modifier::REVERSED);
        }
        frame.render_widget(Paragraph::new(label).style(style), rect);
        if !modal_disabled {
            hits.buttons.push((rect, button));
        }
        x = rect.right().saturating_add(1);
    }
}

fn confirmation(app: &App<'_>) -> String {
    let active = app.latest.profile;
    let current = active.map_or("n/a", |p| app.draft.rule_for(p).mode_name());
    let proposed = active
        .zip(app.latest.hottest.as_ref())
        .zip(app.hw.fan_pair())
        .map_or_else(
            || "n/a".into(),
            |((p, (_, raw)), fans)| match targets_for(app.draft.rule_for(p), *raw, fans, false) {
                (Some([a, b]), hot) => format!("{a}/{b} RPM{}", if hot { " MAX" } else { "" }),
                _ => "Auto (handoff)".into(),
            },
        );
    let scope = match app.draft.scope {
        Scope::OneForAll => format!("One for all: {}", app.draft.shared.mode_name()),
        Scope::ByProfile => {
            let short = |rule: &Profile| {
                if matches!(rule, Profile::Fixed { .. }) {
                    "Fixed"
                } else {
                    rule.mode_name()
                }
            };
            format!(
                "By profile: low-power={} balanced={} performance={}",
                short(&app.draft.low_power),
                short(&app.draft.balanced),
                short(&app.draft.performance)
            )
        }
    };
    format!(
        "Apply {scope}\nActive profile {} · {current} → {proposed}\nNo other tool may write fan targets; sysfs has no exclusive owner.\nPress y to confirm · Esc cancels · a hands back immediately.",
        crate::optional(active)
    )
}

fn notes(frame: &mut Frame<'_>, app: &App<'_>, area: Rect) {
    if let Some(input) = &app.exact {
        let prompt = input.prompt(app.selected_fan);
        frame.render_widget(
            Line::styled(prompt, Style::new().fg(app.color(TEMP)).bold()),
            sub(area, 0, 1),
        );
        let (feedback, color) = input.feedback().map_or(
            ("Enter: draft only · Esc: cancel · Tab: switch unit", STOCK),
            |error| (error, ERROR),
        );
        frame.render_widget(
            Line::styled(feedback, Style::new().fg(app.color(color))),
            sub(area, 1, 1),
        );
        if let Some(fault) = &app.view.fault {
            frame.render_widget(
                Paragraph::new(fault.as_str())
                    .style(Style::new().fg(app.color(ERROR)))
                    .wrap(Wrap { trim: false }),
                sub(area, 2, area.height.saturating_sub(2)),
            );
        }
        return;
    }
    let (main, color) = if app.confirm {
        (confirmation(app), TEMP)
    } else if let Some(fault) = &app.view.fault {
        (fault.clone(), ERROR)
    } else if let Some(error) = &app.config_error {
        (format!("Saved rules blocked: {error}"), ERROR)
    } else if let Some(message) = &app.help {
        (message.clone(), TEMP)
    } else if !app.stock_supported {
        (
            "Stock model unsupported on this kernel or topology. Positive writes disabled.".into(),
            TEMP,
        )
    } else if let Some(diagnostic) = app
        .latest
        .diagnostics
        .first()
        .or_else(|| app.hw.diagnostics.first())
    {
        (diagnostic.clone(), TEMP)
    } else if app.view.armed {
        ("a → Auto now · q → release and quit. The app’s 80/75°C protection requires a running session.".into(), TEMP)
    } else if app.control {
        ("Disarmed: Save keeps settings only. Apply + y starts following. Never run another fan writer.".into(), STOCK)
    } else {
        ("Read-only preview · Tab selects a view · Auto rules use Aurora unchanged · ownership unknown".into(), STOCK)
    };
    frame.render_widget(
        Paragraph::new(main)
            .style(Style::new().fg(app.color(color)))
            .wrap(Wrap { trim: false }),
        area,
    );
}

struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = execute!(
            io::stdout(),
            DisableMouseCapture,
            DisableFocusChange,
            PopKeyboardEnhancementFlags
        );
        let _ = ratatui::try_restore();
    }
}

pub(crate) fn dashboard(
    hw: &Hardware,
    mut controller: Option<&mut Controller<'_>>,
) -> io::Result<()> {
    let signals = SignalFlag::register();
    let result = signals
        .as_ref()
        .map_err(|err| io::Error::new(err.kind(), err.to_string()))
        .and_then(|signals| dashboard_inner(hw, &mut controller, &signals.stop));
    finish(controller, result)
}

fn dashboard_inner(
    hw: &Hardware,
    controller: &mut Option<&mut Controller<'_>>,
    stopping: &AtomicBool,
) -> io::Result<()> {
    if !(io::stdin().is_terminal() && io::stdout().is_terminal()) {
        return Err(io::Error::other(
            "Curve Studio requires a terminal on stdin and stdout; use status or curve instead",
        ));
    }
    let rules = crate::saved(hw);
    let now = boottime();
    let initial = sample(hw);
    let mut app = App::new(
        hw,
        initial,
        rules,
        controller.is_some(),
        std::env::var_os("NO_COLOR").is_some(),
    );
    app.history.push_back((now, app.latest.clone()));
    let _guard = TerminalGuard;
    let mut terminal = ratatui::try_init()?;
    execute!(
        io::stdout(),
        EnableMouseCapture,
        EnableFocusChange,
        PushKeyboardEnhancementFlags(
            KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
                | KeyboardEnhancementFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES
        )
    )?;
    run_session(
        &mut app,
        controller,
        stopping,
        now + TICK,
        boottime,
        |app| {
            let mut hits = HitMap::default();
            terminal.draw(|frame| hits = render(frame, app))?;
            Ok(hits)
        },
        |delay| {
            if event::poll(delay)? && !stopping.load(Ordering::Relaxed) {
                event::read().map(Some)
            } else {
                Ok(None)
            }
        },
    )
}

fn due_sample(
    app: &mut App<'_>,
    controller: &mut Option<&mut Controller<'_>>,
    next: &mut Duration,
    runtime: &mut Option<io::Error>,
    clock: &impl Fn() -> Duration,
) -> bool {
    if clock() < *next {
        return false;
    }
    let snapshot = sample(app.hw);
    let now = clock();
    if let Some(controller) = controller.as_deref_mut() {
        if let Err(err) = controller.tick(&snapshot, now) {
            *runtime = Some(err);
        }
        app.view = controller.view(now);
    }
    app.record(now, snapshot);
    *next = now + TICK;
    true
}

fn perform(
    action: Action,
    app: &mut App<'_>,
    controller: &mut Option<&mut Controller<'_>>,
    stopping: &AtomicBool,
    next: &mut Duration,
) -> io::Result<()> {
    match action {
        Action::Release => {
            if let Some(controller) = controller.as_deref_mut() {
                let result = controller.release();
                app.view = controller.view(boottime());
                result?;
                app.help = Some(
                    "Disarmed. Any owned requests were handed back; readbacks may remain nonzero."
                        .into(),
                );
            } else {
                app.help = Some("Preview only: this session owns no fan requests.".into());
            }
        }
        Action::Save | Action::Arm
            if controller.is_some()
                && app.control
                && !app.view.armed
                && app.config_error.is_none() =>
        {
            // Revalidate storage in case it changed after the dashboard opened.
            if let Err(err) = crate::saved(app.hw) {
                app.config_error = Some(err.to_string());
                return Err(err);
            }
            let fans = app
                .hw
                .fan_pair()
                .ok_or_else(|| io::Error::other("Need two identified fan channels"))?;
            app.draft.validate(fans)?;
            if action == Action::Save {
                profiles::save_profiles(Path::new(profiles::PATH), &app.draft)?;
                app.saved = app.draft.clone();
                app.help = Some("Saved. No rule was armed.".into());
            } else if let Some(controller) = controller.as_deref_mut() {
                if stopping.load(Ordering::Relaxed) {
                    return Ok(());
                }
                let fresh = sample(app.hw);
                let now = boottime();
                if stopping.load(Ordering::Relaxed) {
                    return Ok(());
                }
                let result = controller.arm(app.draft.clone(), &fresh, now);
                app.latest = fresh;
                app.view = controller.view(boottime());
                *next = now + TICK;
                result?;
                app.help = None;
            }
        }
        _ => (),
    }
    Ok(())
}

fn run_session(
    app: &mut App<'_>,
    controller: &mut Option<&mut Controller<'_>>,
    stopping: &AtomicBool,
    mut next: Duration,
    clock: impl Fn() -> Duration,
    mut draw: impl FnMut(&App<'_>) -> io::Result<HitMap>,
    mut read: impl FnMut(Duration) -> io::Result<Option<Event>>,
) -> io::Result<()> {
    let mut runtime = None;
    let mut hits = HitMap::default();
    let mut dirty = true;
    let mut redraw = Duration::ZERO;
    let mut confirm_shown = false;
    while !stopping.load(Ordering::Relaxed) {
        dirty |= due_sample(app, controller, &mut next, &mut runtime, &clock);
        let now = clock();
        if dirty && now >= redraw {
            hits = draw(app)?;
            confirm_shown = app.confirm;
            dirty = false;
            redraw = clock() + FRAME;
        }
        let delay = POLL.min(next.saturating_sub(clock()));
        let delay = if dirty {
            delay.min(redraw.saturating_sub(clock()))
        } else {
            delay
        };
        let Some(event) = read(delay)? else { continue };
        if stopping.load(Ordering::Relaxed) {
            break;
        }
        dirty |= due_sample(app, controller, &mut next, &mut runtime, &clock);
        if app.confirm
            && !confirm_shown
            && matches!(event, Event::Key(k) if k.code == event::KeyCode::Char('y'))
        {
            continue;
        }
        let resize = matches!(event, Event::Resize(..));
        let focus = matches!(event, Event::FocusLost | Event::FocusGained);
        let moved = matches!(event, Event::Mouse(m) if m.kind == event::MouseEventKind::Moved);
        let previous = (
            app.tab,
            app.slot(),
            app.link(),
            app.drag.is_some(),
            app.confirm,
            app.exact.is_some(),
            app.range,
        );
        let inspection = (app.hover_temp, app.cursor);
        let action = handle_event(app, event, &hits);
        if resize {
            hits = HitMap::default();
        } else if focus
            || previous
                != (
                    app.tab,
                    app.slot(),
                    app.link(),
                    app.drag.is_some(),
                    app.confirm,
                    app.exact.is_some(),
                    app.range,
                )
        {
            hits.buttons
                .retain(|&(_, button)| matches!(button, Button::Auto | Button::Quit));
            hits.plot = None;
            hits.knots.clear();
            hits.sliders = [None; 2];
            hits.history = [None; 2];
        }
        if !app.confirm {
            confirm_shown = false;
        }
        dirty |= !moved || inspection != (app.hover_temp, app.cursor);
        if action == Action::Quit {
            break;
        }
        if let Err(err) = perform(action, app, controller, stopping, &mut next) {
            app.help = Some(err.to_string());
            runtime = Some(err);
        }
    }
    runtime.map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        control::{assert_fixture_writes, fixture_controller},
        hardware::fixture::Fixture,
    };
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
    use ratatui::{Terminal, backend::TestBackend};
    use std::cell::Cell;

    fn key(ch: char) -> Event {
        Event::Key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE))
    }

    #[test]
    fn watch_actions_cannot_reach_privileged_operations() {
        let fixture = Fixture::new();
        let hw = fixture.discover();
        let (mut probe, trace) = fixture_controller(&hw);
        let mut app = App::new(&hw, sample(&hw), Ok(Profiles::default()), false, true);
        let mut next = Duration::ZERO;
        for action in [Action::Save, Action::Arm, Action::Release] {
            perform(
                action,
                &mut app,
                &mut None,
                &AtomicBool::new(false),
                &mut next,
            )
            .unwrap();
        }
        assert_eq!(app.view.state, "PREVIEW");
        assert!(!app.view.armed);
        assert_fixture_writes(&fixture, &trace, &[]);
        probe.cleanup().unwrap();
    }

    #[test]
    fn compact_auto_quit_and_signal_flag_release_both_channels() {
        for exit in ['a', 'q', '!'] {
            let fixture = Fixture::new();
            let hw = fixture.discover();
            let (mut controller, trace) = fixture_controller(&hw);
            let mut profiles = Profiles::default();
            profiles.shared = Profile::Fixed { rpm: [2500, 2700] };
            controller
                .arm(profiles.clone(), &sample(&hw), Duration::ZERO)
                .unwrap();
            let mut app = App::new(&hw, sample(&hw), Ok(profiles), true, true);
            app.view = controller.view(Duration::ZERO);
            let mut controller = Some(&mut controller);
            let mut terminal = Terminal::new(TestBackend::new(70, 20)).unwrap();
            let flag = AtomicBool::new(false);
            let mut once = false;
            let result = run_session(
                &mut app,
                &mut controller,
                &flag,
                TICK,
                || Duration::ZERO,
                |app| {
                    let mut hits = HitMap::default();
                    terminal.draw(|frame| hits = render(frame, app)).unwrap();
                    assert!(!hits.editing && hits.plot.is_none());
                    assert!(hits.buttons.iter().any(|(_, b)| *b == Button::Auto));
                    assert!(hits.buttons.iter().any(|(_, b)| *b == Button::Quit));
                    Ok(hits)
                },
                |_| {
                    if exit == '!' {
                        flag.store(true, Ordering::Relaxed);
                        return Ok(None);
                    }
                    if exit == 'a' && once {
                        assert_fixture_writes(
                            &fixture,
                            &trace,
                            &[(1, 2500), (2, 2700), (1, 0), (2, 0)],
                        );
                        return Ok(Some(key('q')));
                    }
                    once = true;
                    Ok(Some(key(exit)))
                },
            );
            finish(controller, result).unwrap();
            assert_fixture_writes(&fixture, &trace, &[(1, 2500), (2, 2700), (1, 0), (2, 0)]);
        }
    }

    #[test]
    fn mouse_motion_does_not_defer_a_due_hot_sample_or_cause_writes_itself() {
        let fixture = Fixture::new();
        let hw = fixture.discover();
        let (mut controller, trace) = fixture_controller(&hw);
        let mut profiles = Profiles::default();
        profiles.shared = Profile::Fixed { rpm: [2500, 2700] };
        controller
            .arm(profiles.clone(), &sample(&hw), Duration::ZERO)
            .unwrap();
        let mut app = App::new(&hw, sample(&hw), Ok(profiles), true, true);
        app.view = controller.view(Duration::ZERO);
        let mut controller = Some(&mut controller);
        let millis = Cell::new(0);
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        let result = run_session(
            &mut app,
            &mut controller,
            &AtomicBool::new(false),
            TICK,
            || Duration::from_millis(millis.get()),
            |app| {
                let mut hits = HitMap::default();
                terminal.draw(|frame| hits = render(frame, app)).unwrap();
                Ok(hits)
            },
            |_| {
                if millis.get() == 1000 {
                    assert_fixture_writes(
                        &fixture,
                        &trace,
                        &[(1, 2500), (2, 2700), (1, 5349), (2, 5777)],
                    );
                    return Ok(Some(key('q')));
                }
                millis.set(millis.get() + 10);
                if millis.get() == 1000 {
                    fixture.put(fixture.sensor("TVDG"), "80000\n");
                }
                Ok(Some(Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Moved,
                    column: 20 + (millis.get() / 10 % 30) as u16,
                    row: 17,
                    modifiers: KeyModifiers::NONE,
                })))
            },
        );
        finish(controller, result).unwrap();
        assert_fixture_writes(
            &fixture,
            &trace,
            &[(1, 2500), (2, 2700), (1, 5349), (2, 5777), (1, 0), (2, 0)],
        );
    }
}
