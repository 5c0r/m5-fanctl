use std::time::Instant;

use gpui::{
    AnyElement, ClickEvent, Context, Div, ElementId, MouseButton, Window, div, prelude::*, px, rgb,
    rgba,
};
use m5_fanctl::policy::{rpm_for, targets_for, thermal_permille};
use m5_fanctl::profiles::{Profile, Scope};
use m5_fanctl::rpm_edit::{LinkMode, RpmUnit};

use crate::chart::{BG, CARD, FAN_A, FAN_B, GRID, HEAT, MUTED, Plot, TEXT, rising_state};
use crate::model::{Mode, POWER_PROFILES, Sample, fan_sample};
use crate::{Desktop, Page, RpmDialog};

impl Render for Desktop {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = match self.page {
            Page::Dashboard => self.dashboard(cx),
            Page::Curves => self.curves(cx),
            Page::History => self.history_page(cx),
        };
        div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(BG))
            .text_color(rgb(TEXT))
            .font_family("sans-serif")
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(Self::on_key))
            .on_mouse_move(cx.listener(Self::move_pointer))
            .capture_any_mouse_up(cx.listener(Self::release_pointer))
            .child(self.header(cx))
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .id(("workspace", self.page as usize))
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .child(content),
                    )
                    .when(self.modal_open(), |el| {
                        el.child(match &self.numeric {
                            Some(dialog) => self.numeric_dialog(dialog, cx),
                            None => self.dialog(cx),
                        })
                    }),
            )
            .child(self.footer(cx))
    }
}

impl Desktop {
    fn header(&self, cx: &Context<Self>) -> Div {
        let profile = self
            .observed_profile()
            .map_or_else(|| "Unknown".into(), |p| p.to_string());
        let (state, color) = match (&self.version, &self.state) {
            (Some(_), Some(state)) if !state.supported => {
                ("Unsupported hardware · read only", HEAT)
            }
            (Some(_), Some(state)) if state.armed => (state.state.as_str(), HEAT),
            (Some(_), Some(state)) => (state.state.as_str(), FAN_A),
            _ if self.preview.is_some() => ("Read-only preview", HEAT),
            _ => ("Connecting…", MUTED),
        };
        stack()
            .flex_none()
            .gap_3()
            .px_5()
            .py_3()
            .border_b_1()
            .border_color(rgb(GRID))
            .child(
                row()
                    .justify_between()
                    .gap_4()
                    .child(
                        stack()
                            .gap_0()
                            .child(
                                div()
                                    .text_xl()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child("M5 Fan Control"),
                            )
                            .child(small("AURORA  /  CURVE STUDIO")),
                    )
                    .child(
                        row()
                            .gap_2()
                            .child(badge(format!("Active profile: {profile}"), TEXT))
                            .child(badge(state, color)),
                    ),
            )
            .child(
                row()
                    .justify_between()
                    .gap_3()
                    .child(row().gap_2().children(Page::ALL.map(|page| {
                        button(
                            page.title(),
                            page.title(),
                            self.can_browse(),
                            self.page == page,
                            cx,
                            move |ui, _| ui.show(page),
                        )
                    })))
                    .child(small(match &self.state {
                        Some(s) if self.version.is_some() => format!(
                            "Saved scope: {}",
                            s.profiles
                                .as_ref()
                                .map_or_else(|| "unavailable".into(), |p| p.scope.to_string())
                        ),
                        _ => "Tab / Shift+Tab switches views".into(),
                    })),
            )
    }

    fn footer(&self, cx: &Context<Self>) -> Div {
        let (status, color) = if self.auto_after_pending {
            (
                "Auto requested; waiting for the current operation to finish.".into(),
                HEAT,
            )
        } else if let Some(op) = self.pending {
            (
                format!(
                    "{}: waiting for the service and any authorization prompt…",
                    op.label()
                ),
                HEAT,
            )
        } else if self.conflict() {
            ("Conflict: saved settings changed. Your draft is preserved; review or reload before saving.".into(), HEAT)
        } else if let Some((notice, error)) = &self.notice {
            (notice.clone(), if *error { HEAT } else { FAN_A })
        } else if let Some(error) = self.state.as_ref().and_then(|s| s.config_error.as_ref()) {
            (format!("Settings unavailable: {error}"), HEAT)
        } else if let Some(reason) = &self.preview {
            (reason.clone(), MUTED)
        } else if self.draft.dirty() {
            (
                "Unsaved draft · Save stores settings without taking control.".into(),
                HEAT,
            )
        } else if self.state.as_ref().is_some_and(|s| s.armed) {
            (
                "Service is armed. Auto hands control back; closing the window does not.".into(),
                HEAT,
            )
        } else {
            (
                "Apply asks before taking control. Auto hands control back to Aurora.".into(),
                MUTED,
            )
        };
        stack()
            .flex_none()
            .gap_2()
            .px_5()
            .py_3()
            .bg(rgb(CARD))
            .border_t_1()
            .border_color(rgb(GRID))
            .when_some(
                self.state.as_ref().and_then(|s| s.fault.as_ref()),
                |el, fault| {
                    el.child(
                        div()
                            .text_sm()
                            .text_color(rgb(HEAT))
                            .child(format!("Controller fault: {fault}")),
                    )
                },
            )
            .child(div().text_sm().text_color(rgb(color)).child(status))
            .child(
                row()
                    .justify_between()
                    .gap_3()
                    .child(
                        row()
                            .gap_2()
                            .when(self.conflict(), |el| {
                                el.child(button(
                                    "reload",
                                    "Reload saved…  R",
                                    self.can_edit_rule(),
                                    false,
                                    cx,
                                    |ui, _| ui.want_reload(),
                                ))
                            })
                            .child(small("Settings and fan control are separate.")),
                    )
                    .child(
                        row()
                            .flex_none()
                            .gap_2()
                            .child(button(
                                "save",
                                "Save  S",
                                self.can_save(),
                                false,
                                cx,
                                Desktop::save,
                            ))
                            .child(button(
                                "apply",
                                "Apply…  Enter",
                                self.can_apply(),
                                true,
                                cx,
                                |ui, _| ui.want_apply(),
                            ))
                            .child(button(
                                "auto",
                                "Auto  A",
                                self.can_auto(),
                                false,
                                cx,
                                Desktop::auto,
                            )),
                    ),
            )
    }

    fn dashboard(&self, cx: &Context<Self>) -> Div {
        let s = self.state.as_ref();
        let snapshot = s.map(|s| &s.snapshot);
        let hottest = snapshot.and_then(|s| s.hottest.as_ref());
        let thermal = snapshot
            .and_then(|s| s.state.zip(s.state_max))
            .map_or_else(|| "n/a".into(), |(n, max)| format!("{n}/{max}"));
        let lease = snapshot
            .and_then(|s| s.lease_s)
            .map_or_else(|| "n/a".into(), |s| format!("{s}s"));
        let renew = s
            .and_then(|s| s.renew_in_s)
            .map_or_else(|| "n/a".into(), |s| format!("{s}s"));
        let temp_card = metric("HOTTEST GUARD SENSOR", temp(hottest.map(|(_, t)| *t)), HEAT)
            .child(small(format!(
                "{}   ·   TCMb {}",
                hottest.map_or("No sensor", |(key, _)| key.as_str()),
                temp(snapshot.and_then(|s| s.t_cmb))
            )))
            .child(small(format!(
                "Cooling state {thermal}   ·   Lease {lease}"
            )));
        let fans = [FAN_A, FAN_B].into_iter().enumerate().map(|(i, color)| {
            let index = i as u8 + 1;
            let readback = s.and_then(|state| fan_sample(&state.snapshot, &state.fans, index));
            let fan = s.and_then(|state| state.fans.iter().find(|fan| fan.index == index));
            let bounds = fan.and_then(|f| f.min.zip(f.max)).map_or_else(
                || "Range n/a".into(),
                |(lo, hi)| format!("Range {lo}–{hi} RPM"),
            );
            let request = s.and_then(|s| s.requested[i]);
            metric(
                if i == 0 {
                    "FAN 1 ACTUAL"
                } else {
                    "FAN 2 ACTUAL"
                },
                rpm(readback.and_then(|r| r.actual)),
                color,
            )
            .child(small(format!(
                "Target {}   ·   Request {}",
                number(readback.and_then(|r| r.target)),
                number(request)
            )))
            .child(small(bounds))
        });
        let mut panel = stack()
            .p_5()
            .gap_4()
            .child(
                row()
                    .justify_between()
                    .gap_2()
                    .child(
                        stack()
                            .gap_1()
                            .child(heading("Live telemetry"))
                            .child(small(s.map_or_else(
                                || "Waiting for sensor data".into(),
                                |s| format!("{} · {}", s.machine, s.kernel),
                            ))),
                    )
                    .child(button(
                        "see-history",
                        "Open History",
                        self.can_browse(),
                        false,
                        cx,
                        |ui, _| ui.show(Page::History),
                    )),
            )
            .child(row().gap_3().child(temp_card).children(fans))
            .child(small(format!(
                "Lease renewal in: {renew} · Target readback does not establish ownership."
            )))
            .child(self.timeline(60, false));
        if let Some(snapshot) = snapshot {
            if let Some(message) = snapshot.diagnostics.first() {
                panel = panel.child(div().text_sm().text_color(rgb(HEAT)).child(message.clone()));
            }
        }
        panel
    }

    fn history_page(&self, cx: &Context<Self>) -> Div {
        let range = Self::HISTORY_RANGES[self.history_range];
        stack().p_5().gap_4()
            .child(row().justify_between().gap_3()
                .child(stack().gap_1().child(heading("Sensor history")).child(small("Session samples only. Hover or use ← / → to inspect; Esc returns to the latest sample.")))
                .child(row().gap_2().children(["1 min", "5 min", "10 min"].into_iter().enumerate().map(|(i, label)| {
                    button(("range", i), label, self.can_browse(), i == self.history_range, cx, move |ui, _| ui.set_range(i))
                }))))
            .child(self.timeline(range, true))
    }

    fn timeline(&self, seconds: u64, inspect: bool) -> Div {
        let now = Instant::now();
        let samples: Vec<_> = self.history.window(now, seconds).collect();
        let chosen = self
            .history_cursor
            .filter(|t| inspect && now.duration_since(*t).as_secs_f32() <= seconds as f32);
        let max_rpm = self
            .state
            .as_ref()
            .and_then(|s| s.fans.iter().filter_map(|f| f.max).max())
            .unwrap_or(0);
        let temperature = Plot::history(&samples, now, seconds, max_rpm, chosen, true);
        let fans = Plot::history(&samples, now, seconds, max_rpm, chosen, false);
        let height = if inspect { 190. } else { 147. };
        let mut plots = stack()
            .gap_3()
            .child(
                card()
                    .p_3()
                    .gap_2()
                    .child(
                        row()
                            .justify_between()
                            .gap_2()
                            .child(heading("Temperature · °C"))
                            .child(
                                row()
                                    .gap_2()
                                    .child(badge("Hottest", HEAT))
                                    .child(badge("TCMb · dashed", TEXT)),
                            ),
                    )
                    .child(temperature.canvas(self.history_bounds[0].clone(), height)),
            )
            .child(
                card()
                    .p_3()
                    .gap_2()
                    .child(
                        row()
                            .justify_between()
                            .gap_2()
                            .child(heading("Fans · RPM"))
                            .child(
                                row()
                                    .gap_2()
                                    .child(badge("Fan 1 · solid", FAN_A))
                                    .child(badge("Fan 2 · dashed", FAN_B))
                                    .child(small("Targets · dotted")),
                            ),
                    )
                    .child(fans.canvas(self.history_bounds[1].clone(), height)),
            );
        if !samples.iter().any(|s| s.has_values()) {
            plots = plots.child(small("No measured telemetry in this time range."));
        } else if inspect {
            let sample = chosen
                .and_then(|t| samples.iter().find(|s| s.time == t).copied())
                .or_else(|| samples.iter().rev().copied().find(|s| s.has_values()));
            if let Some(sample) = sample {
                plots = plots.child(history_caption(sample, now));
            }
        }
        plots
    }

    fn curves(&self, cx: &Context<Self>) -> Div {
        let scope = self.display_scope();
        let edit = self.can_edit();
        let link = self.draft.link(self.profile());
        let rule = self.rule_for_plot();
        let selected = self.profile();
        let stock_profile = self.comparison_profile();
        let raw = self
            .state
            .as_ref()
            .and_then(|s| s.snapshot.hottest.as_ref().map(|(_, t)| *t));
        let model = self
            .state
            .as_ref()
            .filter(|s| s.supported)
            .and_then(|s| Some((self.fan_pair()?, s.trips.as_slice(), s.limit_mc?)));
        let plot = Plot::curves(
            rule.as_ref(),
            model,
            stock_profile,
            (self.draft.knot, self.draft.fan),
            raw,
            self.curve_cursor,
        );
        let chart = card().flex_1().min_w_0().p_3().gap_2()
            .child(row().justify_between().gap_2().child(heading("Fan speed curve")).child(small("% of each fan’s RPM range")))
            .child(row().gap_2().flex_wrap()
                .child(badge("Kernel base · dotted", MUTED))
                .child(badge(format!("Aurora · {stock_profile}"), TEXT))
                .child(badge("Fan 1 ●", FAN_A)).child(badge("Fan 2 ◆", FAN_B)))
            .child(div().on_mouse_down(MouseButton::Left, cx.listener(Self::curve_down))
                .child(plot.canvas(self.curve_bounds.clone(), 292.)))
            .child(small(format!("Temperature · 0–100°C   /   Current hottest: {}", temp(raw))))
            .child(div().text_sm().text_color(rgb(HEAT)).child("For overrides: maximum at 80°C; remains at maximum until below 75°C."))
            .child(if let (Some(t), Some((fans, trips, limit))) = (self.curve_cursor, model) {
                let mc = (t as i32) * 1000;
                let stock = thermal_permille(mc, rising_state(trips, mc), stock_profile, limit);
                let pair = [rpm_for(&fans[0], stock), rpm_for(&fans[1], stock)];
                let draft_text = rule.as_ref().map_or_else(|| "unavailable".into(), |rule| {
                    match targets_for(rule, mc, fans, false) {
                        (Some(rpms), hot) => format!("{} / {} RPM{}", rpms[0], rpms[1], if hot { " · MAX" } else { "" }),
                        _ => "Auto (no request)".into(),
                    }
                });
                small(format!("{t}°C  ·  Aurora {}  ·  Rule {draft_text}", optional_pair(pair, "no thermal request")))
            } else if model.is_none() {
                small("Stock modeling needs verified Aurora hardware. No values are simulated for this machine.")
            } else {
                small("Modeled requests, not measured speeds. Hover or press H to inspect.")
            });
        stack().p_5().gap_4()
            .child(row().justify_between().gap_3()
                .child(stack().gap_1().child(heading("Curve editor")).child(small("Fan rules never change the system power profile.")))
                .child(if self.draft.dirty() { badge("UNSAVED DRAFT", HEAT) }
                    else if edit { badge("SAVED SETTINGS", FAN_A) } else { badge("READ ONLY", MUTED) }))
            .child(card().px_3().py_2().gap_2()
                .child(row().gap_3().flex_wrap().child(small("Scope · G"))
                    .child(button("shared", "One for all", edit, scope == Scope::OneForAll, cx, |ui, _| ui.set_scope(Scope::OneForAll)))
                    .child(button("by-profile", "By power profile", edit, scope == Scope::ByProfile, cx, |ui, _| ui.set_scope(Scope::ByProfile)))
                    .when(scope == Scope::OneForAll, |el| el.child(small("Editing the shared rule"))))
                .when(scope == Scope::ByProfile, |el| el.child(row().gap_3().flex_wrap().child(small("Edit profile · P"))
                    .children(POWER_PROFILES.into_iter().enumerate().map(|(i, p)| {
                        button(("profile", i), p.to_string(), self.can_browse(), p == selected, cx, move |ui, _| ui.pick_profile(p))
                    }))))
                .child(row().gap_3().flex_wrap().child(small("Fan linking · B"))
                    .children([LinkMode::Independent, LinkMode::Delta, LinkMode::SameRpm].into_iter().enumerate().map(|(i, mode)| {
                        button(("link", i), mode.label(), self.can_edit_rule(), link == mode, cx, move |ui, _| ui.set_link(mode))
                    }))
                    .child(small(match link {
                        LinkMode::Independent => "Edit one fan at a time.",
                        LinkMode::Delta => "Move both by the same number of RPM.",
                        LinkMode::SameRpm => "Use the selected fan’s RPM for both, within their common range.",
                    }))))
            .child(div().flex().items_start().gap_3().child(chart).child(self.inspector(rule.as_ref(), cx)))
            .child(small("↑/↓ select knot · ←/→ temperature (or inspect) · 1/2 select fan · +/− RPM · E type value · Esc cancel"))
    }

    fn inspector(&self, rule: Option<&Profile>, cx: &Context<Self>) -> Div {
        let editable = self.can_edit_rule();
        let has_curve = matches!(rule, Some(Profile::Curve { .. }));
        let mut editor = card()
            .flex_none()
            .w(px(260.))
            .p_3()
            .gap_3()
            .child(heading("Rule editor"))
            .child(
                stack().gap_2().child(small("Mode · M")).child(
                    row()
                        .gap_1()
                        .child(button(
                            "mode-auto",
                            "Auto",
                            editable,
                            matches!(rule, Some(Profile::Auto)),
                            cx,
                            |ui, _| ui.set_mode(Mode::Auto),
                        ))
                        .child(button(
                            "mode-fixed",
                            "Fixed",
                            editable,
                            matches!(rule, Some(Profile::Fixed { .. })),
                            cx,
                            |ui, _| ui.set_mode(Mode::Fixed),
                        ))
                        .child(button(
                            "mode-curve",
                            "Curve",
                            editable,
                            has_curve,
                            cx,
                            |ui, _| ui.set_mode(Mode::Curve),
                        )),
                ),
            );
        let rpms = match rule {
            Some(Profile::Fixed { rpm }) => Some(*rpm),
            Some(Profile::Curve { points }) => {
                editor = editor.child(
                    stack()
                        .gap_1()
                        .child(small("Knots · °C / Fan 1 / Fan 2"))
                        .children(points.iter().enumerate().map(|(i, [t, a, b])| {
                            button(
                                ("knot", i),
                                format!("{t}°   /   {a}   /   {b}"),
                                self.can_browse() && self.drag.is_none(),
                                i == self.draft.knot,
                                cx,
                                move |ui, _| {
                                    if ui.can_browse() && ui.drag.is_none() {
                                        ui.draft.knot = i;
                                    }
                                },
                            )
                        })),
                );
                points.get(self.draft.knot).map(|[_, a, b]| [*a, *b])
            }
            Some(Profile::Auto) => {
                editor = editor.child(small("This rule leaves fan control with Aurora. Choosing Auto here does not release an armed session."));
                None
            }
            None => {
                editor = editor.child(small("No saved rule available."));
                None
            }
        };
        if let Some(rpms) = rpms {
            editor = editor.child(
                stack()
                    .gap_1()
                    .child(small("Click a speed to type RPM or % · E"))
                    .children(rpms.into_iter().enumerate().map(|(fan, value)| {
                        row()
                            .gap_1()
                            .justify_between()
                            .child(button(
                                ("select-fan", fan),
                                format!("Fan {}", fan + 1),
                                self.can_browse() && self.drag.is_none(),
                                self.draft.fan == fan,
                                cx,
                                move |ui, _| {
                                    if ui.can_browse() && ui.drag.is_none() {
                                        ui.draft.fan = fan;
                                    }
                                },
                            ))
                            .child(button(
                                ("exact-rpm", fan),
                                rpm(Some(value)),
                                editable && !self.conflict(),
                                false,
                                cx,
                                move |ui, _| ui.open_numeric(fan),
                            ))
                            .child(button(
                                ("decrease-rpm", fan),
                                "−",
                                editable,
                                false,
                                cx,
                                move |ui, _| ui.change_rpm(fan, -100),
                            ))
                            .child(button(
                                ("increase-rpm", fan),
                                "+",
                                editable,
                                false,
                                cx,
                                move |ui, _| ui.change_rpm(fan, 100),
                            ))
                    })),
            );
        }
        if let Some(drag) = &self.drag {
            editor = editor.child(small(format!(
                "{}° / {} / {} → {}° / {} / {}",
                drag.original[0],
                drag.original[1],
                drag.original[2],
                drag.preview[0],
                drag.preview[1],
                drag.preview[2]
            )));
        }
        editor.child(
            row()
                .flex_wrap()
                .gap_1()
                .child(button(
                    "add",
                    "Add  I",
                    editable && has_curve,
                    false,
                    cx,
                    |ui, _| ui.alter_knot(true),
                ))
                .child(button(
                    "delete",
                    "Delete  D",
                    editable && has_curve,
                    false,
                    cx,
                    |ui, _| ui.alter_knot(false),
                ))
                .child(button(
                    "undo",
                    "Undo  U",
                    editable && self.draft.can_undo(self.profile()),
                    false,
                    cx,
                    |ui, _| ui.undo(),
                )),
        )
    }

    fn numeric_dialog(&self, dialog: &RpmDialog, cx: &Context<Self>) -> Div {
        let (lo, hi) = dialog.edit.rpm.range();
        let (min, max) = dialog.edit.rpm.span();
        let profile = self.profile();
        let target = match self.draft.rules.rule_for(profile) {
            Profile::Curve { points } => format!("Knot at {}°C", points[self.draft.knot][0]),
            _ => "Fixed speed".into(),
        };
        let link = self.draft.link(profile);
        let basis = if link == LinkMode::SameRpm {
            "common range"
        } else {
            "this fan’s range"
        };
        let text = if dialog.replace_on_type {
            dialog.text.clone()
        } else {
            format!("{}▏", dialog.text)
        };
        modal(
            card()
                .w(px(530.))
                .p_5()
                .gap_3()
                .child(heading(format!("Edit Fan {} speed", dialog.fan + 1)))
                .child(small(format!("{target} · {}", link.label())))
                .child(
                    row()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .rounded_md()
                                .border_1()
                                .border_color(rgb(0x5384a0))
                                .bg(rgb(BG))
                                .px_3()
                                .py_1()
                                .font_family("monospace")
                                .child(
                                    div()
                                        .when(dialog.replace_on_type, |el| el.bg(rgb(0x243849)))
                                        .child(text),
                                ),
                        )
                        .children([RpmUnit::Rpm, RpmUnit::Percent].into_iter().enumerate().map(
                            |(i, unit)| {
                                button(("rpm-unit", i), unit.label(), true, dialog.unit == unit, cx, move |ui, _| {
                                    if let Some(dialog) = &mut ui.numeric {
                                        dialog.set_unit(unit);
                                    }
                                })
                            },
                        )),
                )
                .child(small(format!("Allowed: {lo}–{hi} RPM.")))
                .child(small(format!(
                    "Percent of {basis}: 0% = {min} RPM (not off); 100% = {max} RPM."
                )))
                .child(small("Type whole RPM or percent with up to two decimals. Tab changes units and resets the entry."))
                .when_some(dialog.error.as_ref(), |el, message| {
                    el.child(div().text_sm().text_color(rgb(HEAT)).child(message.clone()))
                })
                .child(
                    row()
                        .justify_between()
                        .gap_2()
                        .child(small("Draft only · does not save or apply"))
                        .child(
                            row()
                                .gap_2()
                                .child(button("cancel-rpm", "Cancel  Esc", true, false, cx, |ui, _| {
                                    ui.cancel()
                                }))
                                .child(button("commit-rpm", "Set value  Enter", true, true, cx, |ui, _| {
                                    ui.commit_numeric()
                                })),
                        ),
                ),
        )
    }

    fn dialog(&self, cx: &Context<Self>) -> Div {
        let (title, detail, warnings, action) = if self.reload_confirmation {
            (
                "Discard your local draft?",
                "The service has a different saved revision.".into(),
                "Reload will replace your local edits and undo history. It will not write a configuration or change fan control.",
                "Discard and reload  Y",
            )
        } else {
            let scope = self.draft.rules.scope;
            let power = self.observed_profile();
            let planned = self.fan_pair().zip(power).zip(self.state.as_ref().and_then(|s| s.snapshot.hottest.as_ref())).map(|((fans, active), (_, t))| {
                let rule = self.draft.rules.rule_for(active);
                let request = targets_for(rule, *t, fans, false).0;
                format!("Active profile: {active} · {} at {}: {}", rule.mode_name(), temp(Some(*t)), optional_pair(request.map_or([None; 2], |rpm| rpm.map(Some)), "Auto (no request)"))
            }).unwrap_or_else(|| "Active rule or live temperature is unavailable; the service will validate before arming.".into());
            (
                "Allow the service to take over fan control?",
                format!("Saved scope: {scope}\n{planned}"),
                "Other fan-control tools must not write at the same time. The service follows the saved rule for the active profile; Auto returns control to Aurora. Closing this window does not disarm it.",
                "Confirm apply  Y",
            )
        };
        modal(
            card()
                .w(px(530.))
                .p_5()
                .gap_4()
                .child(heading(title))
                .child(div().text_sm().child(detail))
                .child(div().text_sm().text_color(rgb(HEAT)).child(warnings))
                .child(
                    row()
                        .justify_end()
                        .gap_2()
                        .child(button(
                            "cancel-dialog",
                            "Cancel  Esc",
                            true,
                            false,
                            cx,
                            |ui, _| ui.cancel(),
                        ))
                        .child(button("accept-dialog", action, true, true, cx, |ui, cx| {
                            if ui.reload_confirmation {
                                ui.reload();
                            } else {
                                ui.confirm_apply(cx);
                            }
                        })),
                ),
        )
    }
}

fn modal(content: Div) -> Div {
    div()
        .absolute()
        .inset_0()
        .bg(rgba(0x000000b8))
        .occlude()
        .flex()
        .items_center()
        .justify_center()
        .child(content)
}

fn history_caption(sample: &Sample, now: Instant) -> Div {
    let age = now.duration_since(sample.time).as_secs();
    let profile = sample
        .profile
        .map_or_else(|| "unknown profile".into(), |p| p.to_string());
    let [hottest, tcmb] = sample
        .temperature
        .map(|v| v.map_or_else(|| "n/a".into(), |t| format!("{t:.1}°C")));
    small(format!(
        "{age}s ago · {profile} · Hottest {hottest} · TCMb {tcmb} · Actual {} / {} RPM · Targets {} / {} RPM",
        number(sample.actual[0]),
        number(sample.actual[1]),
        number(sample.target[0]),
        number(sample.target[1])
    ))
}

fn button(
    id: impl Into<ElementId>,
    label: impl Into<gpui::SharedString>,
    enabled: bool,
    selected: bool,
    cx: &Context<Desktop>,
    action: impl Fn(&mut Desktop, &mut Context<Desktop>) + 'static,
) -> AnyElement {
    let el = div()
        .id(id)
        .flex_none()
        .px_2()
        .py_1()
        .rounded_md()
        .border_1()
        .text_sm()
        .border_color(rgb(if selected && enabled { 0x5384a0 } else { GRID }))
        .bg(rgb(if selected { 0x243849 } else { 0x1c2637 }))
        .text_color(rgb(if enabled { TEXT } else { MUTED }))
        .child(label.into());
    if enabled {
        el.cursor_pointer()
            .hover(|s| s.bg(rgb(0x334a60)))
            .on_click(cx.listener(move |ui, _: &ClickEvent, window, cx| {
                ui.focus.focus(window, cx);
                action(ui, cx);
                cx.notify();
            }))
            .into_any_element()
    } else {
        el.into_any_element()
    }
}

fn stack() -> Div {
    div().flex().flex_col()
}
fn row() -> Div {
    div().flex().items_center()
}
fn card() -> Div {
    stack()
        .bg(rgb(CARD))
        .border_1()
        .border_color(rgb(GRID))
        .rounded_lg()
}
fn heading(label: impl Into<gpui::SharedString>) -> Div {
    div()
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .child(label.into())
}
fn small(label: impl Into<gpui::SharedString>) -> Div {
    div().text_sm().text_color(rgb(MUTED)).child(label.into())
}
fn badge(label: impl Into<gpui::SharedString>, color: u32) -> Div {
    div()
        .flex_none()
        .bg(rgb(0x222e40))
        .rounded_md()
        .px_2()
        .py_1()
        .text_sm()
        .text_color(rgb(color))
        .child(label.into())
}
fn metric(label: &str, value: String, color: u32) -> Div {
    card()
        .flex_1()
        .min_w_0()
        .p_3()
        .gap_1()
        .child(small(label.to_owned()))
        .child(
            div()
                .text_2xl()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(rgb(color))
                .child(value),
        )
}
fn number(rpm: Option<u32>) -> String {
    rpm.map_or_else(|| "n/a".into(), |rpm| rpm.to_string())
}
fn rpm(value: Option<u32>) -> String {
    value.map_or_else(|| "n/a".into(), |rpm| format!("{rpm} RPM"))
}
fn temp(mc: Option<i32>) -> String {
    mc.map_or_else(
        || "n/a".into(),
        |mc| format!("{:.1}°C", f64::from(mc) / 1000.),
    )
}
fn optional_pair(pair: [Option<u32>; 2], empty: &str) -> String {
    if pair == [None; 2] {
        empty.into()
    } else {
        format!("{} / {} RPM", number(pair[0]), number(pair[1]))
    }
}
