use super::*;
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};

use crate::rpm_edit::{FanBounds, RpmEdit, is_same_rpm, make_same_rpm};

const UNDO_LIMIT: usize = 32;
const NO_BOUNDS: &str = "Both fan RPM bounds are required";
const MAX_INPUT_LEN: usize = 12;

pub(super) struct ExactInput {
    unit: RpmUnit,
    edit: RpmEdit,
    knot: Option<usize>,
    text: String,
    error: Option<String>,
}

impl ExactInput {
    pub(super) fn unit(&self) -> RpmUnit {
        self.unit
    }

    pub(super) fn prompt(&self, fan: usize) -> String {
        let (lo, hi) = self.edit.range();
        let span = if self.unit == RpmUnit::Percent {
            let (min, max) = self.edit.span();
            format!(" · 0–100% of {min}–{max}")
        } else {
            String::new()
        };
        let target = self
            .knot
            .map_or_else(|| "Fixed".into(), |k| format!("P{}", k + 1));
        format!(
            "Type {} · {target} F{}{span} · {lo}–{hi} RPM > {}▏",
            self.unit.label(),
            fan + 1,
            self.text,
        )
    }

    pub(super) fn feedback(&self) -> Option<&str> {
        self.error.as_deref()
    }

    fn set_unit(&mut self, unit: RpmUnit) {
        if self.unit != unit {
            self.unit = unit;
            self.clear();
        }
    }

    fn clear(&mut self) {
        self.text.clear();
        self.error = None;
    }
}

#[derive(Clone, Copy)]
enum Capture {
    Knot {
        plot: Plot,
        press: (u16, u16),
        center: (u16, u16),
    },
    Slider {
        area: Rect,
        press: u16,
    },
}

impl Capture {
    fn area(self) -> Rect {
        match self {
            Self::Knot { plot, .. } => plot.area,
            Self::Slider { area, .. } => area,
        }
    }
}

pub(super) struct Drag {
    pub(super) preview: Profile,
    capture: Capture,
    slot: usize,
    span: (u32, u32),
    edit: RpmEdit,
    knot: Option<usize>,
    original: [u32; 3],
}

impl Drag {
    pub(super) fn description(&self) -> String {
        let [old_temp, old_a, old_b] = self.original;
        let [temp, a, b] = values(&self.preview, self.knot);
        if matches!(self.capture, Capture::Knot { .. }) {
            format!("{old_temp}°C {old_a}/{old_b} → {temp}°C {a}/{b} RPM")
        } else {
            format!("{old_a}/{old_b} → {a}/{b} RPM")
        }
    }

    fn new(app: &App<'_>, fan: usize, capture: Capture) -> Option<Self> {
        let rule = app.rule();
        let bounds = fan_bounds(app)?;
        let (knot, edit) = rpm_edit(app, fan, bounds).ok()?;
        Some(Self {
            preview: rule.clone(),
            capture,
            slot: app.slot(),
            span: bounds[fan],
            edit,
            knot,
            original: values(rule, knot),
        })
    }

    fn update(&mut self, x: u16, y: u16) {
        let old_temp = self.original[0];
        let mut temp = old_temp;
        let fraction = match self.capture {
            Capture::Knot {
                plot,
                press,
                center,
            } => {
                // A grab within one cell of the marker must not make it jump.
                let offset = |value: u16, from: u16, to: u16| {
                    (i32::from(value) - i32::from(from) + i32::from(to))
                        .clamp(0, i32::from(u16::MAX)) as u16
                };
                if x != press.0 {
                    let (lo, hi) = temperature_limits(&self.preview, self.knot.unwrap());
                    let mc = plot.temp(offset(x, press.0, center.0));
                    temp = ((mc + 500) / 1000).clamp(lo as i32, hi as i32) as u32;
                }
                (y != press.1).then(|| plot.pct(offset(y, press.1, center.1)) / 100.0)
            }
            Capture::Slider { area, press } => (x != press).then(|| horizontal_fraction(area, x)),
        };
        let rpm = fraction.map_or_else(
            || self.edit.original(),
            |fraction| {
                // The editor's clamp follows the link mode; pointer position
                // still uses the selected fan's physical percent axis.
                let (min, max) = self.span;
                let raw = f64::from(min) + fraction * f64::from(max - min);
                self.edit.preview(raw.round() as i64, true)
            },
        );
        set_values(&mut self.preview, self.knot, temp, rpm);
    }
}

pub(super) fn handle_event(app: &mut App<'_>, event: Event, hits: &HitMap) -> Action {
    match event {
        Event::Key(key) => handle_key(app, hits, key),
        Event::Mouse(mouse) => handle_mouse(app, hits, mouse),
        Event::Resize(..) | Event::FocusLost | Event::FocusGained => {
            cancel_pending(app);
            Action::None
        }
        _ => Action::None,
    }
}

fn handle_key(app: &mut App<'_>, hits: &HitMap, key: KeyEvent) -> Action {
    let press = matches!(key.kind, KeyEventKind::Press);
    if !(press || matches!(key.kind, KeyEventKind::Repeat)) {
        return Action::None;
    }
    if key.modifiers == KeyModifiers::CONTROL && matches!(key.code, KeyCode::Char('c' | 'z')) {
        return if press {
            always(app, Action::Quit)
        } else {
            Action::None
        };
    }
    if !(key.modifiers - KeyModifiers::SHIFT).is_empty() {
        return Action::None;
    }
    match key.code {
        KeyCode::Char('a') if press => return always(app, Action::Release),
        KeyCode::Char('q') if press => return always(app, Action::Quit),
        KeyCode::Esc => {
            cancel_pending(app);
            app.cursor = None;
            app.help = None;
            return Action::None;
        }
        _ => {}
    }
    if app.confirm {
        if press && key.code == KeyCode::Char('y') && key.modifiers.is_empty() {
            app.confirm = false;
            if hits.editing && ready_to_apply(app) {
                return Action::Arm;
            }
        }
        return Action::None;
    }
    if app.exact.is_some() {
        if hits.editing && app.tab == Tab::Curves && app.editable() {
            exact_key(app, key.code, press);
        } else {
            app.exact = None;
        }
        return Action::None;
    }
    match key.code {
        KeyCode::Tab | KeyCode::BackTab => {
            let backwards =
                key.code == KeyCode::BackTab || key.modifiers.contains(KeyModifiers::SHIFT);
            let next = match (app.tab, backwards) {
                (Tab::Live, false) | (Tab::History, true) => Tab::Curves,
                (Tab::Curves, false) | (Tab::Live, true) => Tab::History,
                (Tab::History, false) | (Tab::Curves, true) => Tab::Live,
            };
            set_tab(app, next);
            return Action::None;
        }
        _ => {}
    }
    // While captured, the parent can suppress stale hitboxes. Switching slots
    // is still possible, but must first discard the captured preview.
    if app.drag.is_some() {
        if press && app.editable() && app.tab == Tab::Curves {
            match key.code {
                KeyCode::Char('g') => set_scope(app, toggle_scope(app.draft.scope)),
                KeyCode::Char('p') if app.draft.scope == Scope::ByProfile => cycle_profile(app),
                _ => {}
            }
        }
        return Action::None;
    }
    if !hits.editing {
        return Action::None;
    }
    if press {
        match key.code {
            KeyCode::Char('s') => return save(app),
            KeyCode::Enter => return begin_confirm(app),
            KeyCode::Char('u') => {
                undo(app);
                return Action::None;
            }
            _ => {}
        }
    }
    match app.tab {
        Tab::Live => {}
        Tab::History => match key.code {
            KeyCode::Char('[') => set_range(app, app.range.saturating_sub(1)),
            KeyCode::Char(']') => set_range(app, (app.range + 1).min(charts::WINDOWS.len() - 1)),
            KeyCode::Left => step_history(app, false),
            KeyCode::Right => step_history(app, true),
            _ => {}
        },
        Tab::Curves => curve_key(app, hits, key.code, press),
    }
    Action::None
}

fn handle_mouse(app: &mut App<'_>, hits: &HitMap, mouse: MouseEvent) -> Action {
    let MouseEvent {
        kind,
        column: x,
        row: y,
        ..
    } = mouse;
    if app.drag.is_some() {
        match kind {
            MouseEventKind::Drag(MouseButton::Left) => {
                app.drag.as_mut().unwrap().update(x, y);
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let mut drag = app.drag.take().unwrap();
                if app.editable() && app.slot() == drag.slot && contains(drag.capture.area(), x, y)
                {
                    drag.update(x, y);
                    commit(app, drag.preview);
                }
            }
            _ => {}
        }
        return Action::None;
    }
    if kind == MouseEventKind::Down(MouseButton::Left) {
        if let Some((_, button)) = hits.buttons.iter().find(|(area, _)| contains(*area, x, y)) {
            return handle_button(app, hits, *button);
        }
    }
    if app.confirm || app.exact.is_some() || !hits.editing {
        return Action::None;
    }
    match (app.tab, kind) {
        (Tab::Curves, MouseEventKind::Down(MouseButton::Left)) if app.editable() => {
            start_drag(app, hits, x, y);
        }
        (Tab::Curves, MouseEventKind::Moved) => {
            let temp = hits
                .plot
                .filter(|plot| contains(plot.area, x, y))
                .map(|plot| {
                    // Inspecting a visible threshold marker must evaluate the
                    // threshold, not the nearby pre-threshold value of its cell.
                    [75_000, 80_000]
                        .into_iter()
                        .find(|&temp| plot.cell(temp, 0.0).0 == x)
                        .unwrap_or_else(|| plot.temp(x))
                });
            if temp.is_some() || !app.inspect_curve {
                app.hover_temp = temp;
            }
        }
        (Tab::History, MouseEventKind::Moved | MouseEventKind::Down(MouseButton::Left)) => {
            if let Some(area) = hits
                .history
                .iter()
                .flatten()
                .copied()
                .find(|area| contains(*area, x, y))
            {
                let window = history_window(app.range);
                if let Some((newest, _)) = app.history.back() {
                    let elapsed = window.mul_f64(1.0 - horizontal_fraction(area, x));
                    // If the app started shortly after boot, keep the target
                    // signed relative to newest rather than underflowing time.
                    let start = newest.saturating_sub(window);
                    app.cursor = app
                        .history
                        .iter()
                        .filter(|(at, _)| *at >= start)
                        .min_by_key(|(at, _)| (*newest - *at).abs_diff(elapsed))
                        .map(|(at, _)| *at);
                }
            }
        }
        _ => {}
    }
    Action::None
}

fn handle_button(app: &mut App<'_>, hits: &HitMap, button: Button) -> Action {
    match button {
        Button::Auto => return always(app, Action::Release),
        Button::Quit => return always(app, Action::Quit),
        Button::TypeRpm(unit)
            if hits.editing && app.tab == Tab::Curves && app.editable() && !app.confirm =>
        {
            start_exact(app, unit);
            return Action::None;
        }
        _ if app.confirm || app.exact.is_some() || !hits.editing => return Action::None,
        _ => {}
    }
    match button {
        Button::Auto | Button::Quit => unreachable!(),
        Button::Tab(tab) => set_tab(app, tab),
        Button::Range(range) if app.tab == Tab::History => set_range(app, range),
        Button::Card(series) => {
            set_tab(app, Tab::History);
            app.highlight = Some(series);
        }
        Button::Undo => undo(app),
        Button::Save => return save(app),
        Button::Apply => return begin_confirm(app),
        Button::Scope(scope) if app.editable() => set_scope(app, scope),
        Button::Mode if app.editable() => cycle_mode(app),
        Button::AddPoint if app.tab == Tab::Curves && app.editable() => {
            edit_curve(app, CurveEdit::Insert)
        }
        Button::Profile if app.editable() && app.draft.scope == Scope::ByProfile => {
            cycle_profile(app)
        }
        Button::Link if app.tab == Tab::Curves && app.editable() => cycle_link(app),
        _ => {}
    }
    Action::None
}

fn cancel_pending(app: &mut App<'_>) {
    app.drag = None;
    app.exact = None;
    app.confirm = false;
    app.hover_temp = None;
    app.inspect_curve = false;
}

fn always(app: &mut App<'_>, action: Action) -> Action {
    cancel_pending(app);
    app.help = None;
    action
}

fn ready_to_control(app: &mut App<'_>) -> bool {
    if !app.control || !app.editable() {
        return false;
    }
    if app.config_error.is_some() {
        app.help = Some("Fix the saved configuration before saving or applying".into());
        return false;
    }
    let Some(fans) = app.hw.fan_pair() else {
        app.help = Some(NO_BOUNDS.into());
        return false;
    };
    match app.draft.validate(fans) {
        Ok(()) => true,
        Err(err) => {
            app.help = Some(err.to_string());
            false
        }
    }
}

fn save(app: &mut App<'_>) -> Action {
    if ready_to_control(app) {
        app.help = None;
        Action::Save
    } else {
        Action::None
    }
}

fn ready_to_apply(app: &mut App<'_>) -> bool {
    if app.editable() && app.view.fault.is_some() && app.view.requested.iter().any(Option::is_some)
    {
        app.help = Some("Release unconfirmed; choose Auto (a) before applying again".into());
        return false;
    }
    ready_to_control(app)
}

fn begin_confirm(app: &mut App<'_>) -> Action {
    if ready_to_apply(app) {
        app.help = None;
        app.confirm = true;
    }
    Action::None
}

fn set_tab(app: &mut App<'_>, tab: Tab) {
    if app.tab != tab {
        cancel_pending(app);
        app.tab = tab;
    }
}

fn toggle_scope(scope: Scope) -> Scope {
    match scope {
        Scope::OneForAll => Scope::ByProfile,
        Scope::ByProfile => Scope::OneForAll,
    }
}

fn set_scope(app: &mut App<'_>, scope: Scope) {
    if app.draft.scope != scope {
        cancel_pending(app);
        app.draft.scope = scope;
        app.knot = 0;
        app.help = None;
    }
}

fn cycle_profile(app: &mut App<'_>) {
    cancel_pending(app);
    app.edit_profile = match app.edit_profile {
        PowerProfile::LowPower => PowerProfile::Balanced,
        PowerProfile::Balanced => PowerProfile::Performance,
        PowerProfile::Performance => PowerProfile::LowPower,
    };
    app.knot = 0;
    app.help = None;
}

fn draft_rule_mut<'a>(app: &'a mut App<'_>) -> &'a mut Profile {
    match (app.draft.scope, app.edit_profile) {
        (Scope::OneForAll, _) => &mut app.draft.shared,
        (Scope::ByProfile, PowerProfile::LowPower) => &mut app.draft.low_power,
        (Scope::ByProfile, PowerProfile::Balanced) => &mut app.draft.balanced,
        (Scope::ByProfile, PowerProfile::Performance) => &mut app.draft.performance,
    }
}

fn commit(app: &mut App<'_>, rule: Profile) {
    if app.rule() != &rule {
        let original = std::mem::replace(draft_rule_mut(app), rule);
        let slot = app.slot();
        let stack = &mut app.undo[slot];
        if stack.len() == UNDO_LIMIT {
            stack.pop_front();
        }
        stack.push_back(original);
        normalize_knot(app);
        app.help = None;
    }
}

fn undo(app: &mut App<'_>) {
    if app.editable() {
        let slot = app.slot();
        let same_rpm = app.link() == LinkMode::SameRpm;
        if let Some(rule) = app.undo[slot].pop_back() {
            if same_rpm && !is_same_rpm(&rule) {
                app.links[slot] = LinkMode::Independent;
            }
            *draft_rule_mut(app) = rule;
            normalize_knot(app);
            app.help = None;
        }
    }
}

fn normalize_knot(app: &mut App<'_>) {
    app.knot = match app.rule() {
        Profile::Curve { points } => app.knot.min(points.len() - 1),
        _ => 0,
    };
}

pub(super) fn fan_bounds(app: &App<'_>) -> Option<FanBounds> {
    let bounds = |fan: &crate::hardware::Fan| {
        fan.min
            .zip(fan.max)
            .filter(|&(min, max)| 0 < min && min < max)
    };
    let [a, b] = app.hw.fan_pair()?;
    Some([bounds(a)?, bounds(b)?])
}

fn cycle_link(app: &mut App<'_>) {
    let mode = app.link().next();
    if mode == LinkMode::SameRpm {
        match normalize_same_rpm(app, app.rule()) {
            Ok(rule) => commit(app, rule),
            Err(error) => {
                app.help = Some(error);
                return;
            }
        }
    }
    let slot = app.slot();
    app.links[slot] = mode;
    app.help = None;
}

fn normalize_same_rpm(app: &App<'_>, rule: &Profile) -> Result<Profile, String> {
    // Auto has no stored RPM targets. Its link mode only affects later edits.
    if matches!(rule, Profile::Auto) {
        return Ok(Profile::Auto);
    }
    let bounds = fan_bounds(app).ok_or(NO_BOUNDS)?;
    make_same_rpm(rule, bounds, app.selected_fan)
}

fn cycle_mode(app: &mut App<'_>) {
    let rule = if matches!(app.rule(), Profile::Curve { .. }) {
        Profile::Auto
    } else {
        let Some(bounds) = fan_bounds(app) else {
            app.help = Some(NO_BOUNDS.into());
            return;
        };
        match app.rule() {
            Profile::Auto => Profile::Fixed {
                rpm: bounds.map(|(min, _)| min),
            },
            Profile::Fixed { .. } => Profile::Curve {
                points: [(55, 10), (65, 30), (70, 45), (75, 60)]
                    .map(|(temp, pct)| {
                        let [a, b] = bounds
                            .map(|(min, max)| min + (u64::from(max - min) * pct / 100) as u32);
                        [temp, a, b]
                    })
                    .into(),
            },
            Profile::Curve { .. } => unreachable!(),
        }
    };
    let rule = if app.link() == LinkMode::SameRpm {
        match normalize_same_rpm(app, &rule) {
            Ok(rule) => rule,
            Err(error) => {
                app.help = Some(error);
                return;
            }
        }
    } else {
        rule
    };
    commit(app, rule);
}

fn values(rule: &Profile, knot: Option<usize>) -> [u32; 3] {
    match rule {
        Profile::Curve { points } => points[knot.unwrap()],
        Profile::Fixed { rpm: [a, b] } => [0, *a, *b],
        Profile::Auto => unreachable!("Auto has no editable RPM"),
    }
}

fn set_values(rule: &mut Profile, knot: Option<usize>, temp: u32, rpm: [u32; 2]) {
    match rule {
        Profile::Curve { points } => points[knot.unwrap()] = [temp, rpm[0], rpm[1]],
        Profile::Fixed { rpm: pair } => *pair = rpm,
        Profile::Auto => unreachable!("Auto has no editable RPM"),
    }
}

fn temperature_limits(rule: &Profile, knot: usize) -> (u32, u32) {
    let Profile::Curve { points } = rule else {
        unreachable!()
    };
    let lo = knot.checked_sub(1).map_or(0, |prev| points[prev][0] + 1);
    let hi = points.get(knot + 1).map_or(79, |next| next[0] - 1);
    (lo, hi)
}

fn rpm_edit(
    app: &App<'_>,
    fan: usize,
    bounds: FanBounds,
) -> Result<(Option<usize>, RpmEdit), String> {
    let rule = app.rule();
    let knot = matches!(rule, Profile::Curve { .. }).then_some(app.knot);
    let edit = RpmEdit::from_rule(rule, knot, bounds, fan, app.link())?;
    Ok((knot, edit))
}

fn start_exact(app: &mut App<'_>, unit: RpmUnit) {
    if let Some(input) = &mut app.exact {
        input.set_unit(unit);
        return;
    }
    if matches!(app.rule(), Profile::Auto) {
        app.help = Some("Select a curve point or fixed pair to type a value".into());
        return;
    }
    let edit = fan_bounds(app)
        .ok_or_else(|| NO_BOUNDS.to_owned())
        .and_then(|bounds| rpm_edit(app, app.selected_fan, bounds));
    match edit {
        Ok((knot, edit)) => {
            cancel_pending(app);
            app.help = None;
            app.exact = Some(ExactInput {
                unit,
                edit,
                knot,
                text: String::new(),
                error: None,
            });
        }
        Err(error) => app.help = Some(error),
    }
}

fn exact_key(app: &mut App<'_>, code: KeyCode, press: bool) {
    let input = app.exact.as_mut().unwrap();
    match code {
        KeyCode::Enter if press && input.error.is_none() => {
            let rpm = match input.edit.from_text(&input.text, input.unit) {
                Ok(rpm) => rpm,
                Err(error) => {
                    input.error = Some(error);
                    return;
                }
            };
            let knot = input.knot;
            app.exact = None;
            commit_rpm(app, knot, rpm);
        }
        KeyCode::Tab | KeyCode::BackTab if press => input.set_unit(match input.unit {
            RpmUnit::Rpm => RpmUnit::Percent,
            RpmUnit::Percent => RpmUnit::Rpm,
        }),
        KeyCode::Char('r') if press => input.set_unit(RpmUnit::Rpm),
        KeyCode::Char('%') if press => input.set_unit(RpmUnit::Percent),
        KeyCode::Backspace => {
            input.text.pop();
            input.error = None;
        }
        KeyCode::Delete => input.clear(),
        KeyCode::Char(c) if c.is_ascii_digit() || matches!(c, '.' | '-') => {
            if input.text.len() == MAX_INPUT_LEN {
                input.error = Some(format!(
                    "Maximum {MAX_INPUT_LEN} characters; Backspace to edit"
                ));
            } else {
                input.text.push(c);
                input.error = None;
            }
        }
        _ => {}
    }
}

fn curve_key(app: &mut App<'_>, hits: &HitMap, code: KeyCode, press: bool) {
    if hits.plot.is_some() {
        if press && code == KeyCode::Char('h') {
            app.inspect_curve = true;
            let initial = app
                .hover_temp
                .or_else(|| app.latest.hottest.as_ref().map(|(_, temp)| *temp))
                .unwrap_or(65_000);
            app.hover_temp = Some(initial.clamp(0, PLOT_MAX_MC));
            return;
        }
        if app.inspect_curve && matches!(code, KeyCode::Left | KeyCode::Right) {
            let step = if code == KeyCode::Left { -1000 } else { 1000 };
            if let Some(temp) = app.hover_temp {
                app.hover_temp = Some((temp + step).clamp(0, PLOT_MAX_MC));
            }
            return;
        }
    }
    if !app.editable() {
        return;
    }
    match code {
        KeyCode::Char('g') if press => set_scope(app, toggle_scope(app.draft.scope)),
        KeyCode::Char('p') if press && app.draft.scope == Scope::ByProfile => cycle_profile(app),
        KeyCode::Char('m') if press => cycle_mode(app),
        KeyCode::Char('b') if press => cycle_link(app),
        KeyCode::Char('r') if press => start_exact(app, RpmUnit::Rpm),
        KeyCode::Char('%') if press => start_exact(app, RpmUnit::Percent),
        KeyCode::Char('1') => app.selected_fan = 0,
        KeyCode::Char('2') => app.selected_fan = 1,
        KeyCode::Up | KeyCode::Down => {
            if let Profile::Curve { points } = app.rule() {
                app.knot = if code == KeyCode::Up {
                    app.knot.saturating_sub(1)
                } else {
                    (app.knot + 1).min(points.len() - 1)
                };
            }
        }
        KeyCode::Char('+' | '=') => adjust_rpm(app, 100),
        KeyCode::Char('-') => adjust_rpm(app, -100),
        KeyCode::Left => edit_curve(app, CurveEdit::Temperature(-1)),
        KeyCode::Right => edit_curve(app, CurveEdit::Temperature(1)),
        KeyCode::Char('i') if press => edit_curve(app, CurveEdit::Insert),
        KeyCode::Char('d') if press => edit_curve(app, CurveEdit::Delete),
        _ => {}
    }
}

fn adjust_rpm(app: &mut App<'_>, delta: i64) {
    if matches!(app.rule(), Profile::Auto) {
        return;
    }
    let Some(bounds) = fan_bounds(app) else {
        app.help = Some(NO_BOUNDS.into());
        return;
    };
    let (knot, edit) = match rpm_edit(app, app.selected_fan, bounds) {
        Ok(edit) => edit,
        Err(error) => {
            app.help = Some(error);
            return;
        }
    };
    let value = i64::from(edit.original()[app.selected_fan]) + delta;
    let (lo, hi) = edit.range();
    if !(i64::from(lo)..=i64::from(hi)).contains(&value) {
        app.help = Some(format!("RPM must stay within {lo}–{hi}"));
        return;
    }
    commit_rpm(app, knot, edit.preview(value, false));
}

fn commit_rpm(app: &mut App<'_>, knot: Option<usize>, rpm: [u32; 2]) {
    let rule = app.rule();
    let temp = values(rule, knot)[0];
    let mut rule = rule.clone();
    set_values(&mut rule, knot, temp, rpm);
    commit(app, rule);
}

enum CurveEdit {
    Temperature(i32),
    Insert,
    Delete,
}

fn edit_curve(app: &mut App<'_>, edit: CurveEdit) {
    let rule = app.rule();
    let Profile::Curve { points } = rule else {
        return;
    };
    let knot = app.knot;
    let row = points[knot];
    let invalid = |app: &mut App<'_>, message: &str| app.help = Some(message.into());
    let points = match edit {
        CurveEdit::Temperature(delta) => {
            let temp = row[0] as i32 + delta;
            let (lo, hi) = temperature_limits(rule, knot);
            if !(lo as i32..=hi as i32).contains(&temp) {
                invalid(
                    app,
                    "Temperature must stay in 0–79°C and between neighboring points",
                );
                return;
            }
            let mut points = points.clone();
            points[knot][0] = temp as u32;
            points
        }
        CurveEdit::Insert => {
            if points.len() == 8 {
                invalid(app, "A curve may have at most 8 points");
                return;
            }
            let next = match points.get(knot + 1) {
                Some(&next) if next[0] > row[0] + 1 => {
                    let temp = row[0] + (next[0] - row[0]) / 2;
                    let Some([a, b]) = app
                        .hw
                        .fan_pair()
                        .and_then(|fans| targets_for(rule, temp as i32 * 1000, fans, false).0)
                    else {
                        invalid(app, NO_BOUNDS);
                        return;
                    };
                    [temp, a, b]
                }
                None if row[0] < 79 => [row[0] + 1, row[1], row[2]],
                _ => {
                    invalid(app, "No whole degree available for a new point");
                    return;
                }
            };
            let mut points = points.clone();
            points.insert(knot + 1, next);
            app.knot += 1;
            points
        }
        CurveEdit::Delete => {
            if points.len() == 2 {
                invalid(app, "A curve must have at least 2 points");
                return;
            }
            let mut points = points.clone();
            points.remove(knot);
            points
        }
    };
    commit(app, Profile::Curve { points });
}

fn start_drag(app: &mut App<'_>, hits: &HitMap, x: u16, y: u16) {
    if let Some((fan, area)) = hits.sliders.iter().enumerate().find_map(|(fan, area)| {
        area.filter(|area| contains(*area, x, y))
            .map(|area| (fan, area))
    }) {
        app.selected_fan = fan;
        app.drag = Drag::new(app, fan, Capture::Slider { area, press: x });
    } else if let (Some(plot), Profile::Curve { points }) = (
        hits.plot.filter(|plot| contains(plot.area, x, y)),
        app.rule(),
    ) {
        let hit = hits
            .knots
            .iter()
            .filter_map(|hit| {
                let (dx, dy) = (x.abs_diff(hit.x), y.abs_diff(hit.y));
                (hit.knot < points.len() && dx <= 1 && dy <= 1).then(|| {
                    (
                        (dx * dx + dy * dy, hit.fan != app.selected_fan, hit.knot),
                        hit,
                    )
                })
            })
            .min_by_key(|&(rank, _)| rank)
            .map(|(_, hit)| hit);
        if let Some(hit) = hit {
            app.selected_fan = hit.fan;
            app.knot = hit.knot;
            app.drag = Drag::new(
                app,
                hit.fan,
                Capture::Knot {
                    plot,
                    press: (x, y),
                    center: (hit.x, hit.y),
                },
            );
        }
    }
    if app.drag.is_some() {
        app.help = None;
        app.hover_temp = None;
        app.inspect_curve = false;
    }
}

fn contains(area: Rect, x: u16, y: u16) -> bool {
    (area.x..area.right()).contains(&x) && (area.y..area.bottom()).contains(&y)
}

fn horizontal_fraction(area: Rect, x: u16) -> f64 {
    let span = area.width.saturating_sub(1);
    f64::from(x.saturating_sub(area.x).min(span)) / f64::from(span.max(1))
}

fn history_window(range: usize) -> Duration {
    Duration::from_secs(charts::WINDOWS[range])
}

fn set_range(app: &mut App<'_>, range: usize) {
    app.range = range;
    if let (Some(cursor), Some((newest, _))) = (app.cursor, app.history.back()) {
        let start = newest.saturating_sub(history_window(range));
        if cursor < start {
            app.cursor = app
                .history
                .iter()
                .find(|(at, _)| *at >= start)
                .map(|(at, _)| *at);
        }
    }
}

fn step_history(app: &mut App<'_>, right: bool) {
    let Some(&(newest, _)) = app.history.back() else {
        return;
    };
    let start = newest.saturating_sub(history_window(app.range));
    let first = app.history.partition_point(|(at, _)| *at < start);
    let oldest = app.history[first].0;
    let from = app.cursor.unwrap_or(newest);
    let mut visible = app.history.iter().skip(first);
    let next = if right {
        visible.find(|(at, _)| *at > from.max(oldest))
    } else {
        visible.rev().find(|(at, _)| *at < from)
    };
    if let Some((at, _)) = next {
        app.cursor = Some(*at);
    } else if from < oldest {
        app.cursor = Some(oldest);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hardware::fixture::Fixture;
    use ratatui::{Terminal, backend::TestBackend};

    fn terminal(width: u16, height: u16) -> Terminal<TestBackend> {
        Terminal::new(TestBackend::new(width, height)).unwrap()
    }

    fn paint(terminal: &mut Terminal<TestBackend>, app: &App<'_>) -> HitMap {
        let mut hits = HitMap::default();
        terminal.draw(|frame| hits = render(frame, app)).unwrap();
        hits
    }

    fn screen(terminal: &Terminal<TestBackend>) -> String {
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    fn key(app: &mut App<'_>, hits: &HitMap, code: KeyCode) -> Action {
        handle_event(
            app,
            Event::Key(KeyEvent::new(code, KeyModifiers::NONE)),
            hits,
        )
    }

    fn type_number(app: &mut App<'_>, hits: &HitMap, text: &str) {
        for ch in text.chars() {
            assert_eq!(key(app, hits, KeyCode::Char(ch)), Action::None);
        }
    }

    fn repeat(app: &mut App<'_>, hits: &HitMap, code: KeyCode) -> Action {
        handle_event(
            app,
            Event::Key(KeyEvent::new_with_kind(
                code,
                KeyModifiers::NONE,
                KeyEventKind::Repeat,
            )),
            hits,
        )
    }

    fn mouse(app: &mut App<'_>, hits: &HitMap, kind: MouseEventKind, at: (u16, u16)) -> Action {
        handle_event(
            app,
            Event::Mouse(MouseEvent {
                kind,
                column: at.0,
                row: at.1,
                modifiers: KeyModifiers::NONE,
            }),
            hits,
        )
    }

    fn button_area(hits: &HitMap, target: Button) -> Rect {
        hits.buttons
            .iter()
            .find(|(_, button)| *button == target)
            .unwrap()
            .0
    }

    fn click(app: &mut App<'_>, hits: &HitMap, target: Button) -> Action {
        let area = button_area(hits, target);
        mouse(
            app,
            hits,
            MouseEventKind::Down(MouseButton::Left),
            (area.x, area.y),
        )
    }

    fn curve() -> Profile {
        Profile::Curve {
            points: vec![[55, 1500, 1700], [65, 2300, 2500], [75, 3600, 4100]],
        }
    }

    fn app(hw: &Hardware, control: bool) -> App<'_> {
        App::new(hw, sample(hw), Ok(Profiles::default()), control, false)
    }

    #[test]
    fn plotted_knot_drag_previews_then_commits_once_without_writes() {
        let fixture = Fixture::new();
        let hw = fixture.discover();
        let mut app = app(&hw, false);
        let mut terminal = terminal(120, 40);
        let hits = paint(&mut terminal, &app);
        click(&mut app, &hits, Button::Tab(Tab::Curves));
        app.draft.shared = curve();
        let hits = paint(&mut terminal, &app);
        let plot = hits.plot.unwrap();
        let knot = hits
            .knots
            .iter()
            .find(|hit| hit.fan == 0 && hit.knot == 1)
            .unwrap();
        let at = (knot.x, knot.y);
        let (x80, _) = plot.cell(80_000, 50.0);
        assert_eq!(
            mouse(&mut app, &hits, MouseEventKind::Moved, (x80, knot.y)),
            Action::None
        );
        assert_eq!(app.hover_temp, Some(80_000));
        paint(&mut terminal, &app);
        let display = screen(&terminal);
        assert!(display.contains("Draft 5349/5777 RPM MAX"));
        key(&mut app, &hits, KeyCode::Char('h'));
        key(&mut app, &hits, KeyCode::Right);
        assert_eq!(app.hover_temp, Some(81_000));
        assert_eq!(app.draft.shared, curve());

        assert_eq!(
            mouse(&mut app, &hits, MouseEventKind::Down(MouseButton::Left), at),
            Action::None
        );
        let goal = plot.cell(69_000, 40.0);
        let stale = HitMap::default();
        assert_eq!(
            mouse(
                &mut app,
                &stale,
                MouseEventKind::Drag(MouseButton::Left),
                goal
            ),
            Action::None
        );
        let preview = app.rule().clone();
        let [temp, a, b] = values(&preview, Some(1));
        assert!(temp.abs_diff(69) <= 1 && a > 2300 && a <= 3600);
        assert_eq!(a % 50, 0);
        assert_eq!(b, 2500);
        assert_eq!(app.draft.shared, curve());
        assert!(app.undo[app.slot()].is_empty());
        assert!(app.drag.as_ref().unwrap().description().contains("→"));
        paint(&mut terminal, &app);
        assert!(screen(&terminal).contains("65°C 2300/2500 →"));
        assert_eq!(
            mouse(
                &mut app,
                &stale,
                MouseEventKind::Up(MouseButton::Left),
                goal
            ),
            Action::None
        );
        assert_eq!(app.draft.shared, preview);
        assert!(app.drag.is_none());
        assert_eq!(app.undo[app.slot()].len(), 1);
        let hits = paint(&mut terminal, &app);
        assert_eq!(click(&mut app, &hits, Button::Save), Action::None);
        assert_eq!(click(&mut app, &hits, Button::Apply), Action::None);
        assert!(!app.confirm);
        assert_eq!(key(&mut app, &hits, KeyCode::Char('y')), Action::None);
        click(&mut app, &hits, Button::Undo);
        assert_eq!(app.draft.shared, curve());
        assert_eq!(app.saved, Profiles::default());
        for fan in [1, 2] {
            assert_eq!(
                std::fs::read_to_string(fixture.hwmon.join(format!("fan{fan}_target"))).unwrap(),
                "0\n"
            );
        }
    }

    #[test]
    fn sliders_clamp_linked_deltas_and_keep_exact_fan_endpoints() {
        let fixture = Fixture::new();
        let hw = fixture.discover();
        let mut app = app(&hw, true);
        let mut terminal = terminal(120, 40);
        let original = Profile::Fixed { rpm: [5000, 5600] };
        app.draft.shared = original.clone();
        let hits = paint(&mut terminal, &app);
        click(&mut app, &hits, Button::Link);
        let area = hits.sliders[0].unwrap();
        let at = (area.x + area.width / 2, area.y);
        let end = (area.right() - 1, area.y);
        mouse(&mut app, &hits, MouseEventKind::Down(MouseButton::Left), at);
        mouse(
            &mut app,
            &hits,
            MouseEventKind::Drag(MouseButton::Left),
            end,
        );
        assert_eq!(app.rule(), &Profile::Fixed { rpm: [5177, 5777] });
        assert_eq!(app.draft.shared, original);
        mouse(&mut app, &hits, MouseEventKind::Up(MouseButton::Left), end);
        assert_eq!(app.draft.shared, Profile::Fixed { rpm: [5177, 5777] });
        let hits = paint(&mut terminal, &app);
        click(&mut app, &hits, Button::Undo);
        assert_eq!(app.draft.shared, original);
        click(&mut app, &hits, Button::Link); // Same RPM normalizes to the selected fan.
        assert_eq!(app.draft.shared, Profile::Fixed { rpm: [5000, 5000] });
        let hits = paint(&mut terminal, &app);
        let second = hits.sliders[1].unwrap();
        let at2 = (second.x + second.width / 2, second.y);
        let end2 = (second.right() - 1, second.y);
        mouse(
            &mut app,
            &hits,
            MouseEventKind::Down(MouseButton::Left),
            at2,
        );
        mouse(&mut app, &hits, MouseEventKind::Up(MouseButton::Left), end2);
        assert_eq!(app.draft.shared, Profile::Fixed { rpm: [5349, 5349] });
        key(&mut app, &hits, KeyCode::Char('u'));
        assert_eq!(app.draft.shared, Profile::Fixed { rpm: [5000, 5000] });
        assert_eq!(app.link(), LinkMode::SameRpm);
        key(&mut app, &hits, KeyCode::Char('u'));
        assert_eq!(app.draft.shared, original);
        assert_eq!(app.link(), LinkMode::Independent);
        mouse(&mut app, &hits, MouseEventKind::Down(MouseButton::Left), at);
        mouse(&mut app, &hits, MouseEventKind::Up(MouseButton::Left), end);
        assert_eq!(app.draft.shared, Profile::Fixed { rpm: [5349, 5600] });
    }

    #[test]
    fn link_keyboard_seeds_equal_targets_only_in_the_current_slot() {
        let fixture = Fixture::new();
        let hw = fixture.discover();
        let mut app = app(&hw, true);
        let mut terminal = terminal(80, 24);
        let hits = paint(&mut terminal, &app);
        key(&mut app, &hits, KeyCode::Char('2'));
        key(&mut app, &hits, KeyCode::Char('b'));
        paint(&mut terminal, &app);
        assert!(screen(&terminal).contains("Same change · b"));
        key(&mut app, &hits, KeyCode::Char('b'));
        paint(&mut terminal, &app);
        assert!(screen(&terminal).contains("Same RPM · b"));
        assert!(app.undo[app.slot()].is_empty());

        key(&mut app, &hits, KeyCode::Char('m'));
        assert_eq!(app.rule(), &Profile::Fixed { rpm: [1350, 1350] });
        key(&mut app, &hits, KeyCode::Char('m'));
        assert_eq!(values(app.rule(), Some(0)), [55, 1792, 1792]);
        assert_eq!(values(app.rule(), Some(2)), [70, 3342, 3342]);
        key(&mut app, &hits, KeyCode::Down);
        key(&mut app, &hits, KeyCode::Char('+'));
        assert_eq!(values(app.rule(), Some(1)), [65, 2778, 2778]);

        key(&mut app, &hits, KeyCode::Char('g'));
        key(&mut app, &hits, KeyCode::Char('m'));
        key(&mut app, &hits, KeyCode::Char('+'));
        assert_eq!(app.rule(), &Profile::Fixed { rpm: [1350, 1450] });
        key(&mut app, &hits, KeyCode::Char('g'));
        assert_eq!(app.link(), LinkMode::SameRpm);
        assert_eq!(values(app.rule(), Some(1)), [65, 2778, 2778]);
        key(&mut app, &hits, KeyCode::Char('b'));
        paint(&mut terminal, &app);
        assert!(screen(&terminal).contains("Independent · b"));
    }

    #[test]
    fn exact_rpm_changes_one_curve_point_without_save_or_arm() {
        let fixture = Fixture::new();
        let hw = fixture.discover();
        let mut app = app(&hw, true);
        let mut terminal = terminal(80, 24);
        app.draft.shared = curve();
        let hits = paint(&mut terminal, &app);
        key(&mut app, &hits, KeyCode::Down);
        key(&mut app, &hits, KeyCode::Char('2'));
        key(&mut app, &hits, KeyCode::Char('b'));
        assert_eq!(key(&mut app, &hits, KeyCode::Char('r')), Action::None);
        // Previously drawn buttons must not click through the numeric editor.
        assert_eq!(click(&mut app, &hits, Button::Save), Action::None);
        assert_eq!(click(&mut app, &hits, Button::Apply), Action::None);
        let hits = paint(&mut terminal, &app);
        assert!(screen(&terminal).contains("Type RPM · P2 F2 · 1700–3800 RPM"));
        assert!(hits.sliders.iter().all(Option::is_none) && hits.knots.is_empty());
        assert_eq!(key(&mut app, &hits, KeyCode::Char('s')), Action::None);
        assert_eq!(key(&mut app, &hits, KeyCode::Char('y')), Action::None);

        type_number(&mut app, &hits, "3801");
        assert_eq!(key(&mut app, &hits, KeyCode::Enter), Action::None);
        paint(&mut terminal, &app);
        assert!(screen(&terminal).contains("3801 RPM is outside the allowed 1700–3800 RPM"));
        assert_eq!(app.draft.shared, curve());
        assert!(app.undo[app.slot()].is_empty());
        key(&mut app, &hits, KeyCode::Delete);
        // A dropped keystroke at the length limit must not commit a valid prefix.
        type_number(&mut app, &hits, "0000000026670");
        assert_eq!(key(&mut app, &hits, KeyCode::Enter), Action::None);
        paint(&mut terminal, &app);
        assert!(screen(&terminal).contains("Maximum 12 characters"));
        assert_eq!(app.draft.shared, curve());
        key(&mut app, &hits, KeyCode::Delete);
        type_number(&mut app, &hits, "2668");
        key(&mut app, &hits, KeyCode::Backspace);
        type_number(&mut app, &hits, "7");
        assert_eq!(key(&mut app, &hits, KeyCode::Enter), Action::None);
        assert!(app.exact.is_none());
        assert_eq!(values(app.rule(), Some(0)), [55, 1500, 1700]);
        assert_eq!(values(app.rule(), Some(1)), [65, 2467, 2667]);
        assert_eq!(values(app.rule(), Some(2)), [75, 3600, 4100]);
        assert_eq!(repeat(&mut app, &hits, KeyCode::Enter), Action::None);
        assert_eq!(key(&mut app, &hits, KeyCode::Char('y')), Action::None);
        assert!(!app.confirm && !app.view.armed);
        assert_eq!(app.saved, Profiles::default());
        assert_eq!(app.undo[app.slot()].len(), 1);
        key(&mut app, &hits, KeyCode::Char('u'));
        assert_eq!(app.draft.shared, curve());
    }

    #[test]
    fn exact_percent_controls_use_common_span_in_both_layouts() {
        let fixture = Fixture::new();
        let hw = fixture.discover();
        for (width, height) in [(120, 40), (80, 24)] {
            let mut app = app(&hw, true);
            let mut terminal = terminal(width, height);
            app.draft.shared = Profile::Fixed { rpm: [4800, 5500] };
            let hits = paint(&mut terminal, &app);
            key(&mut app, &hits, KeyCode::Char('2'));
            key(&mut app, &hits, KeyCode::Char('b'));
            key(&mut app, &hits, KeyCode::Char('b'));
            let normalized = Profile::Fixed { rpm: [5349, 5349] };
            assert_eq!(app.draft.shared, normalized);
            let hits = paint(&mut terminal, &app);
            let [Some(a), Some(b)] = hits.sliders else {
                panic!("expected both physical fan sliders");
            };
            let buf = terminal.backend().buffer();
            assert_eq!(buf[(a.right() - 1, a.y)].symbol(), "○");
            assert_eq!(buf[(b.right() - 1, b.y)].symbol(), "─");
            let display = screen(&terminal);
            assert!(display.contains("Type RPM · r") && display.contains("Type % · %"));
            assert_eq!(
                click(&mut app, &hits, Button::TypeRpm(RpmUnit::Rpm)),
                Action::None
            );
            let hits = paint(&mut terminal, &app);
            assert_eq!(
                click(&mut app, &hits, Button::TypeRpm(RpmUnit::Percent)),
                Action::None
            );
            paint(&mut terminal, &app);
            assert!(screen(&terminal).contains("0–100% of 1350–5349"));
            key(&mut app, &hits, KeyCode::Tab);
            paint(&mut terminal, &app);
            assert!(screen(&terminal).contains("Type RPM · Fixed F2"));
            key(&mut app, &hits, KeyCode::Tab);
            type_number(&mut app, &hits, "100.01");
            assert_eq!(key(&mut app, &hits, KeyCode::Enter), Action::None);
            paint(&mut terminal, &app);
            assert!(screen(&terminal).contains("Enter 0–100%"));
            assert_eq!(app.draft.shared, normalized);
            key(&mut app, &hits, KeyCode::Delete);
            type_number(&mut app, &hits, "37.25");
            assert_eq!(key(&mut app, &hits, KeyCode::Enter), Action::None);
            assert_eq!(app.rule(), &Profile::Fixed { rpm: [2840, 2840] });
            assert!(!app.confirm && !app.view.armed);
            assert_eq!(app.saved, Profiles::default());
            key(&mut app, &hits, KeyCode::Char('u'));
            assert_eq!(app.draft.shared, normalized);
        }
    }

    #[test]
    fn exact_input_cancels_without_edits_and_keeps_escape_actions() {
        let fixture = Fixture::new();
        let hw = fixture.discover();
        let mut app = app(&hw, true);
        let mut terminal = terminal(80, 24);
        let hits = paint(&mut terminal, &app);
        key(&mut app, &hits, KeyCode::Char('r'));
        assert!(app.exact.is_none());
        app.draft.shared = curve();
        let hits = paint(&mut terminal, &app);
        for cancel in [
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            Event::FocusLost,
            Event::Resize(70, 20),
        ] {
            key(&mut app, &hits, KeyCode::Char('%'));
            type_number(&mut app, &hits, "10.5");
            assert_eq!(handle_event(&mut app, cancel, &hits), Action::None);
            assert!(app.exact.is_none());
        }
        key(&mut app, &hits, KeyCode::Char('r'));
        let modal = paint(&mut terminal, &app);
        assert_eq!(click(&mut app, &modal, Button::Auto), Action::Release);
        assert!(app.exact.is_none());
        key(&mut app, &hits, KeyCode::Char('r'));
        assert_eq!(click(&mut app, &modal, Button::Quit), Action::Quit);
        assert!(app.exact.is_none());
        key(&mut app, &hits, KeyCode::Char('r'));
        let ctrl_c = Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(handle_event(&mut app, ctrl_c, &modal), Action::Quit);
        assert!(app.exact.is_none());
        app.view.armed = true;
        key(&mut app, &hits, KeyCode::Char('r'));
        click(&mut app, &hits, Button::TypeRpm(RpmUnit::Percent));
        assert!(app.exact.is_none() && app.undo[app.slot()].is_empty());
        assert_eq!(app.draft.shared, curve());
    }

    #[test]
    fn selection_and_cancelled_captures_never_edit_or_click_through() {
        let fixture = Fixture::new();
        let hw = fixture.discover();
        let mut app = app(&hw, true);
        let mut terminal = terminal(120, 40);
        app.draft.shared = curve();
        let hits = paint(&mut terminal, &app);
        let plot = hits.plot.unwrap();
        let hit = hits
            .knots
            .iter()
            .find(|hit| hit.fan == 1 && hit.knot == 2)
            .unwrap();
        let at = (hit.x + 1, hit.y);
        mouse(&mut app, &hits, MouseEventKind::Down(MouseButton::Left), at);
        mouse(&mut app, &hits, MouseEventKind::Up(MouseButton::Left), at);
        assert_eq!((app.selected_fan, app.knot), (1, 2));
        assert!(app.undo[app.slot()].is_empty());

        let apply = button_area(&hits, Button::Apply);
        let goal = plot.cell(77_000, 85.0);
        mouse(&mut app, &hits, MouseEventKind::Down(MouseButton::Left), at);
        mouse(
            &mut app,
            &hits,
            MouseEventKind::Drag(MouseButton::Left),
            goal,
        );
        assert_ne!(app.rule(), &curve());
        assert_eq!(
            mouse(
                &mut app,
                &hits,
                MouseEventKind::Up(MouseButton::Left),
                (apply.x, apply.y)
            ),
            Action::None
        );
        assert!(!app.confirm);
        assert_eq!(app.draft.shared, curve());

        for cancel in [
            Event::FocusLost,
            Event::Resize(70, 20),
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        ] {
            mouse(&mut app, &hits, MouseEventKind::Down(MouseButton::Left), at);
            mouse(
                &mut app,
                &hits,
                MouseEventKind::Drag(MouseButton::Left),
                goal,
            );
            assert_eq!(handle_event(&mut app, cancel, &hits), Action::None);
            assert!(app.drag.is_none());
            assert_eq!(
                mouse(
                    &mut app,
                    &HitMap::default(),
                    MouseEventKind::Up(MouseButton::Left),
                    goal
                ),
                Action::None
            );
            assert_eq!(app.draft.shared, curve());
        }
        mouse(&mut app, &hits, MouseEventKind::Down(MouseButton::Left), at);
        assert_eq!(
            key(&mut app, &HitMap::default(), KeyCode::Char('a')),
            Action::Release
        );
        assert!(app.drag.is_none());
        mouse(&mut app, &hits, MouseEventKind::Down(MouseButton::Left), at);
        key(&mut app, &HitMap::default(), KeyCode::Char('g'));
        assert_eq!(app.draft.scope, Scope::ByProfile);
        assert!(app.drag.is_none());
        assert_eq!(app.rule(), &Profile::Auto);
        key(&mut app, &hits, KeyCode::Char('g'));
        assert_eq!(app.rule(), &curve());
        mouse(&mut app, &hits, MouseEventKind::Down(MouseButton::Left), at);
        assert_eq!(
            key(&mut app, &HitMap::default(), KeyCode::Tab),
            Action::None
        );
        assert_eq!(app.tab, Tab::History);
        assert!(app.drag.is_none());
        assert!(app.undo[app.slot()].is_empty());
    }

    #[test]
    fn scopes_and_profiles_keep_independent_drafts_and_undo() {
        let fixture = Fixture::new();
        let hw = fixture.discover();
        let mut app = app(&hw, true);
        let mut terminal = terminal(120, 40);
        let hits = paint(&mut terminal, &app);
        assert_eq!(app.draft, Profiles::default());
        key(&mut app, &hits, KeyCode::Char('m'));
        assert_eq!(app.draft.shared, Profile::Fixed { rpm: [1350, 1350] });
        key(&mut app, &hits, KeyCode::Char('m'));
        let shared = app.draft.shared.clone();
        let Profile::Curve { points } = &shared else {
            panic!("expected a seeded curve")
        };
        assert_eq!(
            points.iter().map(|point| point[0]).collect::<Vec<_>>(),
            [55, 65, 70, 75]
        );
        assert_eq!(points[0], [55, 1749, 1792]);
        assert_eq!(points[2], [70, 3149, 3342]);
        key(&mut app, &hits, KeyCode::Char('p'));
        assert_eq!(app.edit_profile, PowerProfile::Balanced);
        let hits = paint(&mut terminal, &app);
        assert!(
            !hits
                .buttons
                .iter()
                .any(|(_, button)| *button == Button::Profile)
        );
        click(&mut app, &hits, Button::Scope(Scope::ByProfile));
        assert_eq!(app.draft.scope, Scope::ByProfile);
        assert_eq!(app.rule(), &Profile::Auto);
        let hits = paint(&mut terminal, &app);
        click(&mut app, &hits, Button::Mode);
        key(&mut app, &hits, KeyCode::Char('2'));
        repeat(&mut app, &hits, KeyCode::Char('+'));
        assert_eq!(app.draft.balanced, Profile::Fixed { rpm: [1350, 1450] });
        click(&mut app, &hits, Button::Profile);
        assert_eq!(app.edit_profile, PowerProfile::Performance);
        key(&mut app, &hits, KeyCode::Char('m'));
        key(&mut app, &hits, KeyCode::Char('u'));
        assert_eq!(app.draft.performance, Profile::Auto);
        assert_eq!(app.draft.balanced, Profile::Fixed { rpm: [1350, 1450] });

        key(&mut app, &hits, KeyCode::Char('g'));
        assert_eq!(app.rule(), &shared);
        key(&mut app, &hits, KeyCode::Char('u'));
        assert_eq!(app.draft.shared, Profile::Fixed { rpm: [1350, 1350] });
        key(&mut app, &hits, KeyCode::Char('g'));
        key(&mut app, &hits, KeyCode::Char('p'));
        assert_eq!(app.edit_profile, PowerProfile::LowPower);
        assert_eq!(app.rule(), &Profile::Auto);
        key(&mut app, &hits, KeyCode::Char('p'));
        assert_eq!(app.edit_profile, PowerProfile::Balanced);
        key(&mut app, &hits, KeyCode::Char('u'));
        assert_eq!(app.draft.balanced, Profile::Fixed { rpm: [1350, 1350] });
        assert_eq!(app.saved, Profiles::default());
        assert!(!app.confirm && !app.view.armed);
    }

    #[test]
    fn keyboard_curve_edits_reject_invalid_geometry_and_destructive_repeats() {
        let fixture = Fixture::new();
        let hw = fixture.discover();
        let mut app = app(&hw, true);
        let mut terminal = terminal(80, 24);
        app.draft.shared = curve();
        let hits = paint(&mut terminal, &app);
        assert!(hits.plot.is_some());
        key(&mut app, &hits, KeyCode::Down);
        key(&mut app, &hits, KeyCode::Right);
        assert_eq!(values(app.rule(), Some(1)), [66, 2300, 2500]);
        key(&mut app, &hits, KeyCode::Char('b'));
        repeat(&mut app, &hits, KeyCode::Char('+'));
        assert_eq!(values(app.rule(), Some(1)), [66, 2400, 2600]);
        key(&mut app, &hits, KeyCode::Char('i'));
        assert_eq!(values(app.rule(), Some(app.knot)), [70, 2933, 3266]);
        let inserted = app.draft.shared.clone();
        repeat(&mut app, &hits, KeyCode::Char('d'));
        assert_eq!(app.draft.shared, inserted);
        key(&mut app, &hits, KeyCode::Char('d'));
        assert_eq!(values(app.rule(), Some(2)), [75, 3600, 4100]);
        key(&mut app, &hits, KeyCode::Char('i'));
        assert_eq!(values(app.rule(), Some(app.knot)), [76, 3600, 4100]);
        key(&mut app, &hits, KeyCode::Up);
        let before = app.draft.shared.clone();
        key(&mut app, &hits, KeyCode::Right);
        assert_eq!(app.draft.shared, before);
        assert!(app.help.as_ref().unwrap().contains("neighboring points"));
    }

    #[test]
    fn add_point_button_inserts_one_undoable_point_in_an_existing_draft() {
        let fixture = Fixture::new();
        let hw = fixture.discover();
        let rule = Profile::Curve {
            points: vec![[35, 1500, 1700], [42, 2200, 2400], [75, 3600, 4100]],
        };
        let profiles = Profiles {
            shared: rule.clone(),
            ..Profiles::default()
        };
        for (width, height) in [(110, 32), (80, 24)] {
            let mut app = App::new(&hw, sample(&hw), Ok(profiles.clone()), true, false);
            let mut terminal = terminal(width, height);
            let hits = paint(&mut terminal, &app);
            assert!(screen(&terminal).contains("Add point · i"));
            assert_eq!(click(&mut app, &hits, Button::AddPoint), Action::None);
            assert_eq!(
                app.draft.shared,
                Profile::Curve {
                    points: vec![
                        [35, 1500, 1700],
                        [38, 1800, 2000],
                        [42, 2200, 2400],
                        [75, 3600, 4100]
                    ]
                }
            );
            assert_eq!(app.knot, 1);
            assert_eq!(app.saved, profiles);
            assert!(!app.view.armed);
            key(&mut app, &hits, KeyCode::Char('u'));
            assert_eq!(app.draft.shared, rule);
        }
    }

    #[test]
    fn mouse_and_keyboard_can_move_a_curve_point_below_forty_to_zero() {
        let fixture = Fixture::new();
        let hw = fixture.discover();
        let mut app = app(&hw, true);
        app.draft.shared = curve();
        let mut terminal = terminal(80, 24);
        let hits = paint(&mut terminal, &app);
        let plot = hits.plot.unwrap();
        let first = hits
            .knots
            .iter()
            .find(|p| p.knot == 0 && p.fan == 0)
            .unwrap();
        let at = (first.x, first.y);
        mouse(&mut app, &hits, MouseEventKind::Down(MouseButton::Left), at);
        mouse(
            &mut app,
            &hits,
            MouseEventKind::Drag(MouseButton::Left),
            (plot.cell(30_000, 0.0).0, first.y),
        );
        assert!(values(app.rule(), Some(0))[0].abs_diff(30) <= 1);
        assert_eq!(values(&app.draft.shared, Some(0))[0], 55);
        mouse(
            &mut app,
            &hits,
            MouseEventKind::Up(MouseButton::Left),
            (plot.area.x, first.y),
        );
        assert_eq!(values(&app.draft.shared, Some(0)), [0, 1500, 1700]);
        let hits = paint(&mut terminal, &app);
        key(&mut app, &hits, KeyCode::Left);
        assert_eq!(values(&app.draft.shared, Some(0))[0], 0);
        assert!(app.help.as_ref().unwrap().contains("0–79°C"));
        key(&mut app, &hits, KeyCode::Right);
        assert_eq!(values(&app.draft.shared, Some(0))[0], 1);
        key(&mut app, &hits, KeyCode::Left);
        assert_eq!(values(&app.draft.shared, Some(0))[0], 0);
    }

    #[test]
    fn undo_evicts_only_the_oldest_edits_at_capacity() {
        let fixture = Fixture::new();
        let hw = fixture.discover();
        let mut app = app(&hw, true);
        app.draft.shared = Profile::Fixed { rpm: [1350, 1350] };
        let mut terminal = terminal(120, 40);
        let hits = paint(&mut terminal, &app);
        for _ in 0..8 {
            repeat(&mut app, &hits, KeyCode::Char('+'));
        }
        for i in 0..UNDO_LIMIT {
            repeat(
                &mut app,
                &hits,
                KeyCode::Char(if i % 2 == 0 { '+' } else { '-' }),
            );
        }
        for _ in 0..=UNDO_LIMIT {
            key(&mut app, &hits, KeyCode::Char('u'));
        }
        assert_eq!(app.draft.shared, Profile::Fixed { rpm: [2150, 1350] });
    }

    #[test]
    fn save_and_arm_are_distinct_and_confirmation_requires_a_fresh_y_press() {
        let fixture = Fixture::new();
        let hw = fixture.discover();
        let mut app = app(&hw, true);
        let mut terminal = terminal(120, 40);
        app.draft.shared = curve();
        let hits = paint(&mut terminal, &app);
        assert_eq!(repeat(&mut app, &hits, KeyCode::Char('s')), Action::None);
        assert_eq!(click(&mut app, &hits, Button::Save), Action::Save);
        assert!(!app.confirm);
        assert_eq!(key(&mut app, &hits, KeyCode::Char('y')), Action::None);
        assert_eq!(repeat(&mut app, &hits, KeyCode::Enter), Action::None);
        assert!(!app.confirm);
        assert_eq!(click(&mut app, &hits, Button::Apply), Action::None);
        assert!(app.confirm);
        let hits = paint(&mut terminal, &app);
        let display = screen(&terminal);
        assert!(display.contains("One for all") && display.contains("Press y to confirm"));
        assert_eq!(repeat(&mut app, &hits, KeyCode::Char('y')), Action::None);
        assert_eq!(key(&mut app, &hits, KeyCode::Enter), Action::None);
        assert_eq!(click(&mut app, &hits, Button::Apply), Action::None);
        let released = KeyEvent::new_with_kind(
            KeyCode::Char('y'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        );
        assert_eq!(
            handle_event(&mut app, Event::Key(released), &hits),
            Action::None
        );
        assert!(app.confirm);
        assert_eq!(key(&mut app, &hits, KeyCode::Char('y')), Action::Arm);
        assert!(!app.confirm);
        assert_eq!(repeat(&mut app, &hits, KeyCode::Char('y')), Action::None);

        app.view.fault = Some("release unconfirmed".into());
        app.view.requested = [Some(2300), None];
        assert_eq!(click(&mut app, &hits, Button::Apply), Action::None);
        assert!(!app.confirm);
        assert!(app.help.as_ref().unwrap().contains("Auto (a)"));
        app.view.requested = [None; 2];
        key(&mut app, &hits, KeyCode::Enter);
        assert!(app.confirm);
        key(&mut app, &hits, KeyCode::Esc);
        assert!(!app.confirm);
        app.view.fault = None;

        key(&mut app, &hits, KeyCode::Enter);
        app.config_error = Some("config changed during confirmation".into());
        assert_eq!(key(&mut app, &hits, KeyCode::Char('y')), Action::None);
        assert!(!app.confirm);
        assert_eq!(key(&mut app, &hits, KeyCode::Char('s')), Action::None);
        key(&mut app, &hits, KeyCode::Enter);
        assert!(!app.confirm);
        key(&mut app, &hits, KeyCode::Char('m'));
        assert_eq!(app.draft.shared, Profile::Auto);

        app.view.armed = true;
        key(&mut app, &hits, KeyCode::Char('g'));
        key(&mut app, &hits, KeyCode::Char('m'));
        assert_eq!(app.draft, Profiles::default());
        assert_eq!(
            key(&mut app, &HitMap::default(), KeyCode::Char('a')),
            Action::Release
        );
        assert_eq!(
            key(&mut app, &HitMap::default(), KeyCode::Char('q')),
            Action::Quit
        );
    }

    #[test]
    fn history_uses_rendered_window_geometry_and_small_screen_leaves_escape_actions() {
        let fixture = Fixture::new();
        let hw = fixture.discover();
        let mut app = app(&hw, false);
        app.mono = true;
        for sec in [450, 700, 950, 980, 1000] {
            let mut snapshot = app.latest.clone();
            if sec == 980 {
                snapshot.t_cmb = None;
                snapshot.fans[0].actual = None;
            }
            app.record(Duration::from_secs(sec), snapshot);
        }
        let mut wide = terminal(120, 40);
        let hits = paint(&mut wide, &app);
        click(&mut app, &hits, Button::Card(1));
        assert_eq!(app.tab, Tab::History);
        assert_eq!(app.highlight, Some(1));
        let hits = paint(&mut wide, &app);
        let left = |hits: &HitMap| {
            let area = hits.history[0].unwrap();
            (area.x, area.y)
        };
        mouse(&mut app, &hits, MouseEventKind::Moved, left(&hits));
        assert_eq!(app.cursor, Some(Duration::from_secs(950)));
        key(&mut app, &hits, KeyCode::Right);
        assert_eq!(app.cursor, Some(Duration::from_secs(980)));
        key(&mut app, &hits, KeyCode::Esc);
        assert_eq!(app.cursor, None);
        key(&mut app, &hits, KeyCode::Left);
        assert_eq!(app.cursor, Some(Duration::from_secs(980)));
        key(&mut app, &hits, KeyCode::Char(']'));
        let hits = paint(&mut wide, &app);
        mouse(&mut app, &hits, MouseEventKind::Moved, left(&hits));
        assert_eq!(app.cursor, Some(Duration::from_secs(700)));
        click(&mut app, &hits, Button::Range(2));
        let hits = paint(&mut wide, &app);
        mouse(&mut app, &hits, MouseEventKind::Moved, left(&hits));
        assert_eq!(app.cursor, Some(Duration::from_secs(450)));
        key(&mut app, &hits, KeyCode::Char('['));
        assert_eq!(app.cursor, Some(Duration::from_secs(700)));
        assert_eq!(app.history.len(), 5);
        assert!(
            wide.backend()
                .buffer()
                .content()
                .iter()
                .all(|cell| cell.fg == Color::Reset && cell.bg == Color::Reset)
        );

        let mut small = terminal(70, 20);
        let hits = paint(&mut small, &app);
        assert!(!hits.editing && hits.history == [None; 2]);
        let display = screen(&small);
        assert!(
            display.contains("PREVIEW")
                && display.contains("Auto [a]")
                && display.contains("Quit [q]")
        );
        assert_eq!(click(&mut app, &hits, Button::Auto), Action::Release);
        assert_eq!(click(&mut app, &hits, Button::Quit), Action::Quit);
        assert_eq!(repeat(&mut app, &hits, KeyCode::Char('a')), Action::None);
    }
}
