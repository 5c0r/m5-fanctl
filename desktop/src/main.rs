mod chart;
mod model;
mod service;
mod view;

use std::time::{Duration, Instant};

use gpui::{
    App, AppContext, Bounds, Context, FocusHandle, KeyDownEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Point, Subscription, Task, TitlebarOptions, Window,
    WindowBounds, WindowOptions, px, size,
};
use m5_fanctl::hardware::Fan;
use m5_fanctl::ipc::{MAX_CONFIG_BYTES, ServiceState};
use m5_fanctl::policy::PowerProfile;
use m5_fanctl::profiles::{Profile, Profiles, Scope};
use m5_fanctl::rpm_edit::{LinkMode, RpmEdit, RpmUnit};

use chart::{PlotBounds, fraction, knot_fraction, project};
use model::{
    Draft, History, Limits, Mode, NumericEdit, POWER_PROFILES, Sample, Version, clamp_temp,
};
use service::{Operation, Poller, Reading};

fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let preview_only = match args.as_slice() {
        [] => false,
        [arg] if arg == "--preview" => true,
        [arg] if arg == "--help" || arg == "-h" => {
            println!(
                "Usage: m5-fanctl-gui [--preview]\n\n--preview  Read local sensors and settings without contacting D-Bus."
            );
            return;
        }
        _ => {
            eprintln!("Usage: m5-fanctl-gui [--preview]");
            std::process::exit(2);
        }
    };
    gpui_platform::application().run(move |cx: &mut App| {
        let result = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::centered(None, size(px(1100.), px(820.)), cx)),
                window_min_size: Some(size(px(770.), px(560.))),
                titlebar: Some(TitlebarOptions {
                    title: Some("M5 Fan Control".into()),
                    ..Default::default()
                }),
                app_id: Some("io.github.m5fanctl".into()),
                ..Default::default()
            },
            move |window, cx| cx.new(|cx| Desktop::new(window, cx, preview_only)),
        );
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        cx.spawn(async move |cx| {
            if let Err(err) = result.await {
                eprintln!("m5-fanctl-gui: {err}");
                let _ = cx.update(|app| app.quit());
            } else {
                let _ = cx.update(|app| app.activate(true));
            }
        })
        .detach();
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Dashboard,
    Curves,
    History,
}

impl Page {
    const ALL: [Self; 3] = [Self::Dashboard, Self::Curves, Self::History];

    fn title(self) -> &'static str {
        match self {
            Self::Dashboard => "Dashboard",
            Self::Curves => "Curves",
            Self::History => "History",
        }
    }
}

struct Drag {
    profile: PowerProfile,
    knot: usize,
    fan: usize,
    start: Point<Pixels>,
    bounds: Bounds<Pixels>,
    edit: RpmEdit,
    original: [u32; 3],
    preview: [u32; 3],
}

struct RpmDialog {
    edit: NumericEdit,
    fan: usize,
    unit: RpmUnit,
    text: String,
    replace_on_type: bool,
    error: Option<String>,
}

impl RpmDialog {
    fn new(edit: NumericEdit, fan: usize) -> Self {
        Self {
            text: edit.rpm.original()[fan].to_string(),
            edit,
            fan,
            unit: RpmUnit::Rpm,
            replace_on_type: true,
            error: None,
        }
    }

    fn set_unit(&mut self, unit: RpmUnit) {
        if self.unit == unit {
            return;
        }
        let rpm = self.edit.rpm.original()[self.fan];
        self.text = match unit {
            RpmUnit::Rpm => rpm.to_string(),
            RpmUnit::Percent => {
                let (lo, hi) = self.edit.rpm.span();
                let span = u64::from(hi - lo);
                let offset = u64::from(rpm.clamp(lo, hi) - lo);
                let percent = (offset * 10_000 + span / 2).checked_div(span).unwrap_or(0);
                format!("{}.{:02}", percent / 100, percent % 100)
            }
        };
        self.unit = unit;
        self.replace_on_type = true;
        self.error = None;
    }
}

struct Desktop {
    focus: FocusHandle,
    page: Page,
    draft: Draft,
    state: Option<ServiceState>,
    version: Option<Version>,
    preview: Option<String>,
    history: History,
    history_range: usize,
    history_cursor: Option<Instant>,
    curve_cursor: Option<u32>,
    keyboard_inspect: bool,
    curve_bounds: PlotBounds,
    history_bounds: [PlotBounds; 2],
    drag: Option<Drag>,
    numeric: Option<RpmDialog>,
    confirmation: Option<Version>,
    reload_confirmation: bool,
    pending: Option<Operation>,
    auto_after_pending: bool,
    awaiting_snapshot: bool,
    epoch: u64,
    notice: Option<(String, bool)>,
    _poll: Task<()>,
    _window_observers: [Subscription; 2],
}

impl Desktop {
    const HISTORY_RANGES: [u64; 3] = [60, 300, 600];

    fn new(window: &mut Window, cx: &mut Context<Self>, preview_only: bool) -> Self {
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        let executor = cx.background_executor().clone();
        let poll = cx.spawn(async move |entity, cx| {
            let mut poller = Poller::default();
            loop {
                let Ok(epoch) = entity.update(cx, |ui, _| ui.epoch) else {
                    break;
                };
                let start = Instant::now();
                let (next, reading) = executor
                    .spawn(async move {
                        let reading = poller.read(preview_only).await;
                        (poller, reading)
                    })
                    .await;
                poller = next;
                if entity
                    .update(cx, |ui, cx| {
                        if epoch == ui.epoch {
                            ui.observe(reading, Instant::now());
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
                executor
                    .timer(Duration::from_secs(1).saturating_sub(start.elapsed()))
                    .await;
            }
        });
        let resized = cx.observe_window_bounds(window, |ui, _, cx| {
            ui.drag = None;
            ui.curve_bounds.set(None);
            ui.history_bounds.iter().for_each(|bounds| bounds.set(None));
            cx.notify();
        });
        let deactivated = cx.observe_window_activation(window, |ui, window, cx| {
            if !window.is_window_active() {
                ui.cancel();
                cx.notify();
            }
        });
        Self {
            focus,
            page: Page::Dashboard,
            draft: Draft::default(),
            state: None,
            version: None,
            preview: None,
            history: History::default(),
            history_range: 1,
            history_cursor: None,
            curve_cursor: None,
            keyboard_inspect: false,
            curve_bounds: Default::default(),
            history_bounds: Default::default(),
            drag: None,
            numeric: None,
            confirmation: None,
            reload_confirmation: false,
            pending: None,
            auto_after_pending: false,
            awaiting_snapshot: false,
            epoch: 0,
            notice: None,
            _poll: poll,
            _window_observers: [resized, deactivated],
        }
    }

    fn observe(&mut self, reading: Reading, now: Instant) {
        let (state, version, preview) = match reading {
            Reading::Service { state, version } => (Some(state), Some(version), None),
            Reading::Local { state, reason } => (state, None, Some(reason)),
        };
        let source =
            |version: &Option<Version>| version.as_ref().map(|v| (v.bus.clone(), v.owner.clone()));
        let source_changed = source(&version) != source(&self.version) || self.state.is_none();
        self.awaiting_snapshot = false;
        self.history.prune(now);
        if let Some(state) = &state {
            self.history.push(Sample::read(
                &state.snapshot,
                &state.fans,
                now,
                source_changed,
            ));
        }
        if self.version != version {
            self.cancel();
        }
        if self.pending.is_none()
            && let Some((version, profiles)) = version.as_ref().zip(
                state
                    .as_ref()
                    .filter(|s| s.supported)
                    .and_then(|s| s.profiles.as_ref()),
            )
            && self.draft.observe(version, profiles)
        {
            self.cancel();
        }
        let old_limits = self.limits();
        self.state = state;
        self.version = version;
        self.preview = preview;
        if self.draft.edit_profile.is_none()
            && let Some(profile) = self.observed_profile()
        {
            self.draft.select_profile(profile);
            self.cancel();
        }
        if !self.can_edit() || self.limits() != old_limits {
            self.cancel();
        } else if self.numeric.is_some() && self.conflict() {
            self.numeric = None;
        }
    }

    fn observed_profile(&self) -> Option<PowerProfile> {
        self.state.as_ref().and_then(|s| s.snapshot.profile)
    }

    fn profile(&self) -> PowerProfile {
        self.draft.active_profile(self.observed_profile())
    }

    fn comparison_profile(&self) -> PowerProfile {
        if self.display_scope() == Scope::OneForAll {
            self.observed_profile().unwrap_or(PowerProfile::Balanced)
        } else {
            self.profile()
        }
    }

    fn display_scope(&self) -> Scope {
        if (self.version.is_some() && self.draft.ready()) || self.draft.dirty() {
            self.draft.rules.scope
        } else {
            self.state
                .as_ref()
                .and_then(|s| s.profiles.as_ref())
                .map_or(Scope::OneForAll, |p| p.scope)
        }
    }

    fn fan_pair(&self) -> Option<&[Fan; 2]> {
        let pair: &[Fan; 2] = self.state.as_ref()?.fans.as_slice().try_into().ok()?;
        Limits::from_fans(pair)?;
        Some(pair)
    }

    fn limits(&self) -> Option<Limits> {
        Limits::from_fans(self.fan_pair()?)
    }

    fn can_edit(&self) -> bool {
        self.version.is_some()
            && self.draft.ready()
            && self.pending.is_none()
            && !self.awaiting_snapshot
            && self.state.as_ref().is_some_and(|s| {
                s.supported && !s.armed && s.profiles.is_some() && s.config_error.is_none()
            })
            && self.fan_pair().is_some()
    }

    fn armed(&self) -> bool {
        self.state.as_ref().is_some_and(|s| s.armed)
    }

    fn modal_open(&self) -> bool {
        self.confirmation.is_some() || self.reload_confirmation || self.numeric.is_some()
    }

    fn can_browse(&self) -> bool {
        !self.armed() && !self.modal_open()
    }

    fn can_edit_rule(&self) -> bool {
        self.can_edit() && !self.modal_open() && self.drag.is_none()
    }

    fn remote(&self) -> Option<(&Version, &Profiles)> {
        self.version
            .as_ref()
            .zip(self.state.as_ref()?.profiles.as_ref())
    }

    fn conflict(&self) -> bool {
        self.draft.dirty()
            && self
                .remote()
                .is_some_and(|(version, profiles)| !self.draft.matches_remote(version, profiles))
    }

    fn config_ready(&self) -> bool {
        self.can_edit_rule()
            && self
                .remote()
                .is_some_and(|(version, profiles)| self.draft.matches_remote(version, profiles))
    }

    fn can_save(&self) -> bool {
        self.config_ready() && self.draft.dirty()
    }
    fn can_apply(&self) -> bool {
        self.config_ready() && !self.draft.dirty()
    }
    fn can_auto(&self) -> bool {
        self.version.is_some()
            && self.state.as_ref().is_some_and(|s| s.supported)
            && self.pending != Some(Operation::Auto)
            && !self.auto_after_pending
    }

    fn cancel(&mut self) {
        self.drag = None;
        self.numeric = None;
        self.confirmation = None;
        self.reload_confirmation = false;
    }

    fn show(&mut self, page: Page) {
        if !self.can_browse() {
            return;
        }
        self.cancel();
        self.page = page;
        self.history_cursor = None;
        self.curve_cursor = None;
        self.keyboard_inspect = false;
    }

    fn rule_for_plot(&self) -> Option<Profile> {
        let state = self.state.as_ref()?;
        let source = if self.draft.dirty()
            || self.can_edit()
            || (self.pending.is_some() && self.draft.ready())
        {
            &self.draft.rules
        } else {
            state.profiles.as_ref()?
        };
        let mut rule = source.rule_for(self.profile()).clone();
        if let (Some(drag), Profile::Curve { points }) = (&self.drag, &mut rule) {
            points[drag.knot] = drag.preview;
        }
        Some(rule)
    }

    fn want_apply(&mut self) {
        if self.can_apply() {
            self.reload_confirmation = false;
            self.confirmation.clone_from(&self.version);
        }
    }

    fn confirm_apply(&mut self, cx: &mut Context<Self>) {
        let Some(version) = self.confirmation.take() else {
            return;
        };
        if self.can_apply() && self.version.as_ref() == Some(&version) {
            self.start(Operation::Apply, version, String::new(), cx);
        } else {
            self.notice = Some((
                "Apply canceled: the service or configuration changed.".into(),
                true,
            ));
        }
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        if !self.can_save() {
            return;
        }
        let Some(fans) = self.fan_pair() else { return };
        if let Err(err) = self.draft.rules.validate(fans) {
            self.notice = Some((format!("Cannot save: {err}"), true));
            return;
        }
        match (
            serde_json::to_string(&self.draft.rules),
            self.version.clone(),
        ) {
            (Ok(json), Some(version)) if json.len() <= MAX_CONFIG_BYTES => {
                self.start(Operation::Save, version, json, cx)
            }
            _ => self.notice = Some(("Cannot encode the draft for the service.".into(), true)),
        }
    }

    fn auto(&mut self, cx: &mut Context<Self>) {
        self.cancel();
        if !self.can_auto() {
            return;
        }
        if self.pending.is_some() {
            self.auto_after_pending = true;
            return;
        }
        if let Some(version) = self.version.clone() {
            self.start(Operation::Auto, version, String::new(), cx);
        }
    }

    fn start(&mut self, op: Operation, version: Version, json: String, cx: &mut Context<Self>) {
        self.cancel();
        self.pending = Some(op);
        self.notice = None;
        let executor = cx.background_executor().clone();
        cx.spawn(async move |entity, cx| {
            let (mut version, result) = executor
                .spawn(async move {
                    let result = service::command(op, &version, &json).await;
                    (version, result)
                })
                .await;
            let _ = entity.update(cx, |ui, cx| {
                // Drop only requests issued before the command completed; a stale
                // poll must not roll back an acknowledged Save or reported handoff.
                ui.epoch = ui.epoch.wrapping_add(1);
                ui.awaiting_snapshot = true;
                ui.pending = None;
                ui.notice = Some(match result {
                    Ok(Some(revision)) => {
                        version.revision = revision;
                        ui.draft.saved(version.clone());
                        (
                            "Saved by the service. No fan control was applied.".into(),
                            false,
                        )
                    }
                    Ok(None) if op == Operation::Auto => (
                        "Service accepted Auto. Actual RPM may take time to settle.".into(),
                        false,
                    ),
                    Ok(None) => (
                        "Service accepted Apply. Live state shows what it is requesting.".into(),
                        false,
                    ),
                    Err(err) => (format!("{} was not confirmed: {err}", op.label()), true),
                });
                if std::mem::take(&mut ui.auto_after_pending) {
                    // Auto is explicit, but runs after the in-flight operation
                    // so a delayed Apply cannot win after a successful handoff.
                    ui.start(Operation::Auto, version, String::new(), cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn want_reload(&mut self) {
        if self.can_edit_rule() && self.conflict() {
            self.reload_confirmation = true;
        }
    }

    fn reload(&mut self) {
        self.reload_confirmation = false;
        if self.can_edit_rule()
            && self.conflict()
            && let Some((version, profiles)) = self.remote()
        {
            self.draft.reload(version.clone(), profiles.clone());
            self.notice = Some((
                "Loaded the latest saved settings. Local draft discarded.".into(),
                false,
            ));
        }
    }

    fn set_mode(&mut self, mode: Mode) {
        if self.can_edit_rule()
            && let Some(limits) = self.limits()
        {
            self.notice = self
                .draft
                .set_mode(self.profile(), mode, limits)
                .err()
                .map(|message| (message, true));
        }
    }

    fn set_link(&mut self, link: LinkMode) {
        if self.can_edit_rule()
            && let Some(limits) = self.limits()
        {
            self.notice = self
                .draft
                .set_link(self.profile(), link, limits)
                .err()
                .map(|message| (message, true));
        }
    }

    fn set_scope(&mut self, scope: Scope) {
        if self.can_edit_rule() {
            self.draft.select_scope(scope);
            self.notice = None;
        }
    }

    fn pick_profile(&mut self, profile: PowerProfile) {
        if self.can_browse() && self.display_scope() == Scope::ByProfile {
            self.drag = None;
            self.draft.select_profile(profile);
        }
    }

    fn alter_knot(&mut self, add: bool) {
        if !self.can_edit_rule() {
            return;
        }
        let profile = self.profile();
        let result = if add {
            self.draft.add(profile)
        } else {
            self.draft.delete(profile)
        };
        self.notice = result.err().map(|message| (message.into(), true));
    }

    fn undo(&mut self) {
        if self.can_edit_rule() {
            self.draft.undo(self.profile());
            self.notice = None;
        }
    }

    fn change_rpm(&mut self, fan: usize, delta: i32) {
        if !self.can_edit_rule() {
            return;
        }
        let Some(limits) = self.limits() else { return };
        self.notice = self
            .draft
            .step_rpm(self.profile(), fan, delta, limits)
            .err()
            .map(|message| (message, true));
    }

    fn open_numeric(&mut self, fan: usize) {
        if !self.can_edit_rule() || self.page != Page::Curves {
            return;
        }
        let Some(limits) = self.limits() else { return };
        let profile = self.profile();
        let Some((version, saved)) = self
            .version
            .as_ref()
            .zip(self.state.as_ref().and_then(|s| s.profiles.as_ref()))
        else {
            return;
        };
        match self
            .draft
            .begin_numeric(profile, fan, limits, version, saved)
        {
            Ok(edit) => self.numeric = Some(RpmDialog::new(edit, fan)),
            Err(message) => self.notice = Some((message, true)),
        }
    }

    fn commit_numeric(&mut self) {
        let Some(mut dialog) = self.numeric.take() else {
            return;
        };
        if !self.can_edit() || self.page != Page::Curves {
            return;
        }
        let Some(limits) = self.limits() else { return };
        let profile = self.profile();
        let Some(remote) = self
            .version
            .as_ref()
            .zip(self.state.as_ref().and_then(|s| s.profiles.as_ref()))
        else {
            return;
        };
        match self.draft.commit_numeric(
            &dialog.edit,
            profile,
            limits,
            remote,
            (&dialog.text, dialog.unit),
        ) {
            Ok(()) => self.notice = None,
            Err(message) => {
                dialog.error = Some(message);
                self.numeric = Some(dialog);
            }
        }
    }

    fn numeric_key(&mut self, event: &KeyDownEvent) {
        if event.keystroke.modifiers.control {
            return;
        }
        let key = event.keystroke.key.as_str();
        if key == "enter" {
            if !event.is_held {
                self.commit_numeric();
            }
            return;
        }
        let Some(dialog) = &mut self.numeric else {
            return;
        };
        match key {
            "tab" if !event.is_held => dialog.set_unit(match dialog.unit {
                RpmUnit::Rpm => RpmUnit::Percent,
                RpmUnit::Percent => RpmUnit::Rpm,
            }),
            "backspace" => {
                if std::mem::take(&mut dialog.replace_on_type) {
                    dialog.text.clear();
                } else {
                    dialog.text.pop();
                }
                dialog.error = None;
            }
            _ => {
                let typed = event.keystroke.key_char.as_deref().unwrap_or(key);
                if let [byte] = typed.as_bytes()
                    && (byte.is_ascii_digit() || (*byte == b'.' && dialog.unit == RpmUnit::Percent))
                {
                    if std::mem::take(&mut dialog.replace_on_type) {
                        dialog.text.clear();
                    }
                    if dialog.text.len() < 12 {
                        dialog.text.push(char::from(*byte));
                        dialog.error = None;
                    }
                }
            }
        }
    }

    fn change_temp(&mut self, delta: i32) {
        if !self.can_edit_rule() {
            return;
        }
        let profile = self.profile();
        let Profile::Curve { mut points } = self.draft.rules.rule_for(profile).clone() else {
            return;
        };
        let i = self.draft.knot.min(points.len() - 1);
        points[i][0] = clamp_temp(&points, i, points[i][0].saturating_add_signed(delta));
        self.draft.replace_rule(profile, Profile::Curve { points });
        self.notice = None;
    }

    fn change_selection(&mut self, delta: isize) {
        if let Profile::Curve { points } = self.draft.rules.rule_for(self.profile()) {
            self.draft.knot = self
                .draft
                .knot
                .saturating_add_signed(delta)
                .min(points.len().saturating_sub(1));
        }
    }

    fn curve_down(&mut self, event: &MouseDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(bounds) = self
            .curve_bounds
            .get()
            .filter(|b| b.contains(&event.position))
        else {
            return;
        };
        if !self.can_edit_rule() {
            return;
        }
        let Some(limits) = self.limits() else { return };
        let profile = self.profile();
        let Profile::Curve { points } = self.draft.rules.rule_for(profile) else {
            return;
        };
        let mut nearest: Option<(f32, usize, usize, [u32; 3])> = None;
        for (i, knot) in points.iter().enumerate() {
            // Prefer the selected fan on coincident knots.
            for fan in [self.draft.fan, 1 - self.draft.fan] {
                let pos = project(bounds, knot_fraction(limits, fan, *knot));
                let delta = pos - event.position;
                let distance = ((delta.x / px(1.)).powi(2) + (delta.y / px(1.)).powi(2)).sqrt();
                if distance <= 10. && nearest.is_none_or(|(old, ..)| distance < old) {
                    nearest = Some((distance, i, fan, *knot));
                }
            }
        }
        if let Some((_, knot, fan, original)) = nearest {
            let edit = match self.draft.rpm_edit(profile, Some(knot), fan, limits) {
                Ok(edit) => edit,
                Err(message) => {
                    self.notice = Some((message, true));
                    cx.notify();
                    return;
                }
            };
            self.draft.knot = knot;
            self.draft.fan = fan;
            self.drag = Some(Drag {
                profile,
                knot,
                fan,
                start: event.position,
                bounds,
                edit,
                original,
                preview: original,
            });
            cx.notify();
        }
    }

    fn drag_value(&self, drag: &Drag, mouse: Point<Pixels>) -> Option<[u32; 3]> {
        if !self.can_edit() || self.curve_bounds.get() != Some(drag.bounds) {
            return None;
        }
        let limits = self.limits()?;
        let Profile::Curve { points } = self.draft.rules.rule_for(drag.profile) else {
            return None;
        };
        let [x, y] = fraction(drag.bounds, mouse);
        let [sx, sy] = fraction(drag.bounds, drag.start);
        let temp = drag.original[0].saturating_add_signed(((x - sx) * 100.).round() as i32);
        let vertical = (mouse.y - drag.start.y).abs() >= px(2.);
        let [a, b] = if vertical {
            let rpm = limits.at_fraction(
                drag.fan,
                limits.fraction(drag.fan, drag.original[drag.fan + 1]) + y - sy,
            );
            drag.edit.preview(i64::from(rpm), true)
        } else {
            drag.edit.original()
        };
        Some([clamp_temp(points, drag.knot, temp), a, b])
    }

    fn move_pointer(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if !self.can_browse() {
            return;
        }
        if let Some(drag) = &self.drag {
            let update = (event.pressed_button == Some(MouseButton::Left))
                .then(|| self.drag_value(drag, event.position))
                .flatten();
            match (update, self.drag.as_mut()) {
                (Some(value), Some(drag)) if drag.preview != value => {
                    drag.preview = value;
                    cx.notify();
                }
                (None, _) => {
                    self.drag = None;
                    cx.notify();
                }
                _ => {}
            }
        } else if self.page == Page::Curves {
            if let Some(bounds) = self
                .curve_bounds
                .get()
                .filter(|b| b.contains(&event.position))
            {
                let temp = (fraction(bounds, event.position)[0] * 100.).round() as u32;
                if self.curve_cursor != Some(temp) {
                    self.curve_cursor = Some(temp);
                    cx.notify();
                }
            }
        } else if self.page == Page::History {
            let bounds = self
                .history_bounds
                .iter()
                .filter_map(|cell| cell.get())
                .find(|b| b.contains(&event.position));
            if let Some(bounds) = bounds {
                let now = Instant::now();
                let range = Self::HISTORY_RANGES[self.history_range];
                let age = (1. - fraction(bounds, event.position)[0]) * range as f32;
                let nearest = self
                    .history
                    .window(now, range)
                    .filter(|s| s.has_values())
                    .min_by(|a, b| {
                        let diff =
                            |s: &Sample| (now.duration_since(s.time).as_secs_f32() - age).abs();
                        diff(a).total_cmp(&diff(b))
                    })
                    .map(|sample| sample.time);
                if self.history_cursor != nearest {
                    self.history_cursor = nearest;
                    cx.notify();
                }
            }
        }
    }

    fn release_pointer(&mut self, event: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if event.button != MouseButton::Left {
            return;
        }
        let Some(drag) = self.drag.take() else { return };
        if drag.bounds.contains(&event.position)
            && let Some(point) = self.drag_value(&drag, event.position)
            && let Profile::Curve { mut points } = self.draft.rules.rule_for(drag.profile).clone()
        {
            points[drag.knot] = point;
            self.draft
                .replace_rule(drag.profile, Profile::Curve { points });
            self.notice = None;
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn set_range(&mut self, range: usize) {
        self.history_range = range.min(Self::HISTORY_RANGES.len() - 1);
        self.history_cursor = None;
    }

    fn step_history(&mut self, newer: bool) {
        let range = Self::HISTORY_RANGES[self.history_range];
        let mut times = self
            .history
            .window(Instant::now(), range)
            .filter(|s| s.has_values())
            .map(|s| s.time);
        self.history_cursor = match (self.history_cursor, newer) {
            (None, _) => times.last(),
            (Some(cursor), true) => times.find(|time| *time > cursor).or(Some(cursor)),
            (Some(cursor), false) => times
                .take_while(|time| *time < cursor)
                .last()
                .or(Some(cursor)),
        };
    }

    fn on_key(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let modifiers = event.keystroke.modifiers;
        if modifiers.alt || modifiers.platform {
            return;
        }
        if key == "escape" {
            if self.drag.is_some() || self.modal_open() {
                self.cancel();
            } else {
                self.history_cursor = None;
                self.curve_cursor = None;
                self.keyboard_inspect = false;
            }
        } else if !event.is_held && key == "a" && !modifiers.control {
            self.auto(cx);
        } else if self.armed() {
            return;
        } else if self.numeric.is_some() {
            self.numeric_key(event);
        } else if self.confirmation.is_some() || self.reload_confirmation {
            if !event.is_held && !modifiers.control && key == "y" {
                if self.confirmation.is_some() {
                    self.confirm_apply(cx);
                } else {
                    self.reload();
                }
            } else {
                return;
            }
        } else if self.drag.is_some() {
            return;
        } else if modifiers.control {
            match key {
                "s" if !event.is_held => self.save(cx),
                "z" if !event.is_held && self.page == Page::Curves => self.undo(),
                _ => return,
            }
        } else if !event.is_held && key == "tab" {
            let current = Page::ALL.iter().position(|&p| p == self.page).unwrap_or(0);
            self.show(Page::ALL[(current + if modifiers.shift { 2 } else { 1 }) % 3]);
        } else if !event.is_held && key == "s" {
            self.save(cx);
        } else if !event.is_held && key == "enter" {
            self.want_apply();
        } else if self.page == Page::History {
            match key {
                "left" | "right" => self.step_history(key == "right"),
                "[" => self.set_range(self.history_range.saturating_sub(1)),
                "]" => self.set_range(self.history_range + 1),
                _ => return,
            }
        } else if self.page == Page::Curves {
            match key {
                "b" if !event.is_held => self.set_link(self.draft.link(self.profile()).next()),
                "e" if !event.is_held => self.open_numeric(self.draft.fan),
                "g" if !event.is_held => {
                    self.set_scope(if self.draft.rules.scope == Scope::OneForAll {
                        Scope::ByProfile
                    } else {
                        Scope::OneForAll
                    })
                }
                "p" if !event.is_held => {
                    let index = POWER_PROFILES
                        .iter()
                        .position(|&p| p == self.profile())
                        .unwrap_or(1);
                    self.pick_profile(POWER_PROFILES[(index + 1) % 3]);
                }
                "m" if !event.is_held => {
                    self.set_mode(match self.draft.rules.rule_for(self.profile()) {
                        Profile::Auto => Mode::Fixed,
                        Profile::Fixed { .. } => Mode::Curve,
                        Profile::Curve { .. } => Mode::Auto,
                    })
                }
                "1" => self.draft.fan = 0,
                "2" => self.draft.fan = 1,
                "i" if !event.is_held => self.alter_knot(true),
                "delete" | "d" if !event.is_held => self.alter_knot(false),
                "u" if !event.is_held => self.undo(),
                "r" if !event.is_held => self.want_reload(),
                "up" | "down" => self.change_selection(if key == "down" { 1 } else { -1 }),
                "left" | "right" => {
                    let delta = if key == "right" { 1 } else { -1 };
                    if self.keyboard_inspect {
                        self.curve_cursor = Some(
                            self.curve_cursor
                                .unwrap_or(65)
                                .saturating_add_signed(delta)
                                .min(100),
                        );
                    } else {
                        self.change_temp(delta);
                    }
                }
                "h" if !event.is_held => {
                    self.keyboard_inspect = !self.keyboard_inspect;
                    self.curve_cursor = if self.keyboard_inspect {
                        Some(self.curve_cursor.unwrap_or(65))
                    } else {
                        None
                    };
                }
                "=" | "+" => self.change_rpm(self.draft.fan, 100),
                "-" => self.change_rpm(self.draft.fan, -100),
                _ => return,
            }
        } else {
            return;
        }
        cx.stop_propagation();
        cx.notify();
    }
}
