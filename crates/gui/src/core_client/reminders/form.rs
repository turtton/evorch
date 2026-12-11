//! The registration form in the reminders popup.
//!
//! A repeat is written in one of a few fixed forms (`every 3h`, `Mon-Fri 09:00`,
//! `daily 09:00`, cron `0 9 * * 1-5`). The form never reads it itself: the core does, with
//! the rules of a registration, and the form shows what the core made of it before anything
//! is sent. A single time is read here, as it always was.
use super::{Effect, Intent, Model, Prefill, Target, display, format_instant};
use chrono::{DateTime, Local, NaiveDateTime, TimeDelta, TimeZone};
use chrono_tz::Tz;
use egui::Ui;
use workbench_protocol::{
    conversation::{self, ReminderEnd, ReminderSchedulePreview, ReminderTiming},
    wire::UnixMillis,
};

pub(super) const LOCAL_INPUT: &str = "%Y-%m-%d %H:%M";
/// How long the input stays unchanged before the core is asked about it.
pub(super) const DEBOUNCE_SECS: f64 = 0.35;
const DEFAULT_COUNT: &str = "10";
const MIN_LEAD: TimeDelta = TimeDelta::minutes(5);
const MAX_SPAN: TimeDelta = TimeDelta::days(180);
const SHOWN: &str = "%a %b %d %H:%M";

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
enum Mode {
    #[default]
    Once,
    Repeat,
}

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
enum EndKind {
    #[default]
    Count,
    Until,
}

/// What the core is asked to read, and what a reading of it is matched against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewInput {
    pub(super) rule: String,
    pub(super) timezone: Option<String>,
    pub(super) end: ReminderEnd,
}

#[derive(Clone)]
struct OriginalUntil {
    at: UnixMillis,
    text: String,
    clock: Clock,
}

#[derive(Clone)]
struct Draft {
    /// The re-registration this draft was filled from.
    applied: Option<String>,
    body: String,
    mode: Mode,
    when: String,
    rule: String,
    zone: String,
    end: EndKind,
    count: String,
    until: String,
    /// The end of the registration this draft came from, to the millisecond. It stands for
    /// the typed text for as long as neither the text nor the clock it is read in changes.
    original_until: Option<OriginalUntil>,
    notice: Option<&'static str>,
    last_input: Option<PreviewInput>,
    changed_at: f64,
    last_operation: Option<(String, ReminderTiming, String)>,
}

impl Default for Draft {
    fn default() -> Self {
        Self {
            applied: None,
            body: String::new(),
            mode: Mode::Once,
            when: String::new(),
            rule: String::new(),
            zone: String::new(),
            end: EndKind::Count,
            count: DEFAULT_COUNT.into(),
            until: String::new(),
            original_until: None,
            notice: None,
            last_input: None,
            changed_at: 0.0,
            last_operation: None,
        }
    }
}

/// Why the form cannot send yet: nothing is wrong with an unfinished input, but a wrong
/// one is said so.
enum Problem {
    Incomplete(&'static str),
    Invalid(String),
}

/// Where the times of an `until` are read: a weekday rule runs in a zone, an interval has
/// none and follows this computer's clock.
#[derive(Clone, Copy, PartialEq)]
enum Clock {
    Local,
    Zone(Tz),
}

impl Clock {
    fn parse(self, text: &str) -> Result<UnixMillis, &'static str> {
        match self {
            Self::Local => local_input(&Local, text),
            Self::Zone(zone) => local_input(&zone, text),
        }
    }

    fn input(self, at: UnixMillis) -> Option<String> {
        let at = DateTime::from_timestamp_millis(i64::try_from(at.get()).ok()?)?;
        Some(match self {
            Self::Local => at.with_timezone(&Local).format(LOCAL_INPUT).to_string(),
            Self::Zone(zone) => at.with_timezone(&zone).format(LOCAL_INPUT).to_string(),
        })
    }
}

pub(super) fn zone_of(name: &str) -> Tz {
    name.trim().parse().unwrap_or(Tz::UTC)
}

/// An interval rule has no zone; anything else is a weekday rule in the typed zone or the
/// core host's own. The core still has the last word on the rule.
fn clock(rule: &str, zone: &str, default: &conversation::ReminderDefaultZone) -> Clock {
    if rule.trim_start().to_ascii_lowercase().starts_with("every") {
        return Clock::Local;
    }
    let typed = zone.trim();
    Clock::Zone(zone_of(if typed.is_empty() {
        &default.name
    } else {
        typed
    }))
}

fn local_input(tz: &impl TimeZone, text: &str) -> Result<UnixMillis, &'static str> {
    let naive = NaiveDateTime::parse_from_str(text.trim(), LOCAL_INPUT)
        .map_err(|_| "Enter a date and time as YYYY-MM-DD HH:MM")?;
    let value = tz
        .from_local_datetime(&naive)
        .single()
        .ok_or("That local time is ambiguous or does not exist. Choose a different time.")?;
    Ok(UnixMillis(
        u64::try_from(value.timestamp_millis()).map_err(|_| "Choose a later date")?,
    ))
}

impl Draft {
    /// The form of a registration read for registering it again. A time or an end that has
    /// passed is left empty for a current one.
    fn from_template(
        template: &conversation::ReminderTemplate,
        default: &conversation::ReminderDefaultZone,
        now: DateTime<Local>,
    ) -> Self {
        let mut draft = Self {
            body: template.body.clone(),
            ..Self::default()
        };
        let now_ms = u64::try_from(now.timestamp_millis()).unwrap_or(0);
        match &template.timing {
            ReminderTiming::Once { due_at } => {
                if due_at.get() >= now_ms + 300_000 {
                    draft.when = Clock::Local.input(*due_at).unwrap_or_default();
                } else {
                    draft.notice = Some("The original time has passed. Choose a new one.");
                }
            }
            ReminderTiming::Repeat {
                rule,
                timezone,
                end,
            } => {
                draft.mode = Mode::Repeat;
                draft.rule.clone_from(rule);
                draft.zone = timezone.clone().unwrap_or_default();
                match end {
                    ReminderEnd::Count { count } => draft.count = count.to_string(),
                    ReminderEnd::Until { until } => {
                        draft.end = EndKind::Until;
                        if until.get() > now_ms {
                            let clock = clock(rule, &draft.zone, default);
                            draft.until = clock.input(*until).unwrap_or_default();
                            draft.original_until = Some(OriginalUntil {
                                at: *until,
                                text: draft.until.clone(),
                                clock,
                            });
                        } else {
                            draft.notice =
                                Some("The original end time has passed. Choose a new one.");
                        }
                    }
                }
            }
        }
        draft
    }

    fn once(&self, now: DateTime<Local>) -> Result<UnixMillis, Problem> {
        if self.when.trim().is_empty() {
            return Err(Problem::Incomplete(
                "Enter when, as YYYY-MM-DD HH:MM in your time.",
            ));
        }
        let at = local_input(&Local, &self.when).map_err(|e| Problem::Invalid(e.into()))?;
        let at_time = DateTime::from_timestamp_millis(i64::try_from(at.get()).unwrap_or(i64::MAX))
            .ok_or_else(|| Problem::Invalid("Choose a time that can be scheduled".into()))?;
        let lead = at_time.signed_duration_since(now);
        if lead < MIN_LEAD {
            return Err(Problem::Invalid(
                "Choose a time at least 5 minutes from now".into(),
            ));
        }
        if lead > MAX_SPAN {
            return Err(Problem::Invalid(
                "Choose a time within 180 days from now".into(),
            ));
        }
        Ok(at)
    }

    fn repeat(
        &self,
        default: &conversation::ReminderDefaultZone,
        now: DateTime<Local>,
    ) -> Result<PreviewInput, Problem> {
        let rule = self.rule.trim();
        if rule.is_empty() {
            return Err(Problem::Incomplete(
                "Write a rule: every 6h, daily 09:00, Mon-Fri 09:00 or 0 9 * * 1-5.",
            ));
        }
        let end = match self.end {
            EndKind::Count => {
                let count = self.count.trim().parse::<u32>().map_err(|_| {
                    Problem::Invalid("Enter the number of times as a whole number, 1 to 30".into())
                })?;
                ReminderEnd::Count { count }
            }
            EndKind::Until => {
                if self.until.trim().is_empty() {
                    return Err(Problem::Incomplete(
                        "Enter the last time, as YYYY-MM-DD HH:MM.",
                    ));
                }
                let clock = clock(rule, &self.zone, default);
                let until = match &self.original_until {
                    Some(original) if original.text == self.until && original.clock == clock => {
                        original.at
                    }
                    _ => clock
                        .parse(&self.until)
                        .map_err(|e| Problem::Invalid(e.into()))?,
                };
                if i64::try_from(until.get()).unwrap_or(i64::MAX) <= now.timestamp_millis() {
                    return Err(Problem::Invalid("Choose a later end time".into()));
                }
                ReminderEnd::Until { until }
            }
        };
        let zone = self.zone.trim();
        Ok(PreviewInput {
            rule: rule.to_owned(),
            timezone: (!zone.is_empty()).then(|| zone.to_owned()),
            end,
        })
    }
}

/// What the form needs from the popup around it.
pub(super) struct Form<'a> {
    pub(super) model: &'a Model,
    pub(super) target: &'a Target,
    pub(super) active_count: u32,
    pub(super) default_zone: &'a conversation::ReminderDefaultZone,
}

/// Whether an input has rested long enough for the core to be asked about it.
fn debounce_elapsed(changed_at: f64, now: f64) -> bool {
    now - changed_at >= DEBOUNCE_SECS
}

pub(super) fn show(ui: &mut Ui, form: &Form<'_>, effects: &mut Vec<Effect>) {
    let (project, thread) = form.target;
    let model = form.model;
    let key = ui
        .scope_id()
        .with(("reminder-draft", project.as_str(), thread.as_str()));
    let mut draft: Draft = ui.data(|d| d.get_temp(key)).unwrap_or_default();
    let now = Local::now();
    if draft
        .last_operation
        .as_ref()
        .is_some_and(|op| Some(&op.2) == model.completed.as_ref())
    {
        draft = Draft::default();
    }
    if let Some(prefill) = &model.prefill
        && draft.applied.as_deref() != Some(prefill.token.as_str())
    {
        draft = Draft::from_template(&prefill.template, form.default_zone, now);
        draft.applied = Some(prefill.token.clone());
    }
    let prefill = model.prefill.as_ref();
    ui.add_enabled_ui(!model.busy(), |ui| {
        if let Some(prefill) = prefill {
            header(ui, prefill, &mut draft, effects, form.target);
        }
        ui.horizontal(|ui| {
            ui.selectable_value(&mut draft.mode, Mode::Once, "Once");
            ui.selectable_value(&mut draft.mode, Mode::Repeat, "Repeat");
        });
        let timing = match draft.mode {
            Mode::Once => once_fields(ui, &mut draft, now),
            Mode::Repeat => repeat_fields(ui, &mut draft, form, effects, now),
        };
        if let Some(notice) = draft.notice.filter(|_| timing.is_none()) {
            note(ui, notice, false);
        }
        ui.add(
            egui::TextEdit::multiline(&mut draft.body)
                .desired_rows(2)
                .desired_width(f32::INFINITY)
                .hint_text("What should the Orchestrator do?"),
        );
        let too_long = draft.body.len() > conversation::MAX_REMINDER_BODY_BYTES;
        if too_long {
            ui.label("Reminder text must be at most 2,048 bytes");
        }
        ui.horizontal(|ui| {
            ui.label(format!("{} / 8 active", form.active_count));
            let replaces = prefill.is_some_and(|p| p.template.active && !p.original_cancelled);
            let label = if replaces {
                "Cancel original and schedule"
            } else {
                "Schedule reminder"
            };
            let body_ok = !draft.body.trim().is_empty() && !too_long;
            let ready = timing.as_ref().filter(|_| body_ok);
            if ui
                .add_enabled(ready.is_some(), egui::Button::new(label))
                .clicked()
                && let Some(timing) = ready
            {
                let stored = draft
                    .last_operation
                    .as_ref()
                    .filter(|v| v.0 == draft.body && v.1 == *timing);
                let operation =
                    stored.map_or_else(|| uuid::Uuid::new_v4().to_string(), |v| v.2.clone());
                draft.last_operation =
                    Some((draft.body.clone(), timing.clone(), operation.clone()));
                let request = conversation::ScheduleReminder {
                    project: project.clone(),
                    thread: thread.clone(),
                    client_operation_id: operation,
                    timing: timing.clone(),
                    body: draft.body.clone(),
                };
                effects.push(Effect::Reminder(match prefill {
                    Some(p) if replaces => Intent::Replace(
                        conversation::CancelReminder {
                            project: project.clone(),
                            thread: thread.clone(),
                            id: p.template.id.clone(),
                        },
                        request,
                    ),
                    _ => Intent::Schedule(request),
                }));
            }
        });
    });
    ui.data_mut(|d| d.insert_temp(key, draft));
}

/// What registering again is: whose it was, what happens to the original, and who the new
/// registration is by.
fn header(
    ui: &mut Ui,
    prefill: &Prefill,
    draft: &mut Draft,
    effects: &mut Vec<Effect>,
    target: &Target,
) {
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.strong("Register again");
            if ui.small_button("Discard").clicked() {
                *draft = Draft {
                    applied: draft.applied.clone(),
                    ..Draft::default()
                };
                effects.push(Effect::Reminder(Intent::DiscardReregister(target.clone())));
            }
        });
        let original = match &prefill.template.creator {
            conversation::ReminderCreator::Human => "you".to_owned(),
            conversation::ReminderCreator::Agent { role, .. } => role.clone(),
        };
        ui.label(format!("Originally registered by {original}"));
        ui.label("New registration by: you (Human)");
        ui.label(if prefill.original_cancelled {
            "The original is cancelled. Nothing new is registered yet."
        } else if prefill.template.active {
            "The original is still active. It is cancelled first, then the new one is registered."
        } else {
            "The original has ended. Only the new one is registered."
        });
    });
}

fn once_fields(ui: &mut Ui, draft: &mut Draft, now: DateTime<Local>) -> Option<ReminderTiming> {
    ui.horizontal_wrapped(|ui| {
        for (mins, label) in [(30, "In 30 min"), (60, "In 1 hour")] {
            if ui.button(label).clicked()
                && let Some(time) = now.checked_add_signed(TimeDelta::minutes(mins))
            {
                draft.when = time.format(LOCAL_INPUT).to_string();
            }
        }
        let today = now.date_naive();
        for (date, hour, label) in [
            (Some(today), 21, "Tonight 21:00"),
            (today.succ_opt(), 9, "Tomorrow 09:00"),
        ] {
            if ui.button(label).clicked()
                && let Some(time) = date.and_then(|d| d.and_hms_opt(hour, 0, 0))
            {
                draft.when = time.format(LOCAL_INPUT).to_string();
            }
        }
    });
    ui.add(
        egui::TextEdit::singleline(&mut draft.when)
            .desired_width(f32::INFINITY)
            .hint_text("YYYY-MM-DD HH:MM (local time)"),
    );
    match draft.once(now) {
        Ok(due_at) => {
            note(ui, &format!("Once · {}", display(due_at, SHOWN)), false);
            Some(ReminderTiming::Once { due_at })
        }
        Err(problem) => {
            problem_line(ui, &problem);
            None
        }
    }
}

fn repeat_fields(
    ui: &mut Ui,
    draft: &mut Draft,
    form: &Form<'_>,
    effects: &mut Vec<Effect>,
    now: DateTime<Local>,
) -> Option<ReminderTiming> {
    ui.horizontal_wrapped(|ui| {
        for (label, rule) in [
            ("Every 6 hours", "every 6h"),
            ("Every day 09:00", "daily 09:00"),
            ("Weekdays 09:00", "Mon-Fri 09:00"),
            ("Every Mon 10:00", "Mon 10:00"),
        ] {
            if ui.button(label).clicked() {
                draft.rule = rule.into();
            }
        }
    });
    ui.add(
        egui::TextEdit::singleline(&mut draft.rule)
            .desired_width(f32::INFINITY)
            .hint_text("every 6h · Mon-Fri 09:00 · daily 09:00 · 0 9 * * 1-5"),
    );
    ui.horizontal(|ui| {
        ui.selectable_value(&mut draft.end, EndKind::Count, "After");
        ui.selectable_value(&mut draft.end, EndKind::Until, "Until");
        match draft.end {
            EndKind::Count => {
                ui.add(egui::TextEdit::singleline(&mut draft.count).desired_width(48.0))
                    .accessible_name("Number of times");
                ui.label("times, the first included");
            }
            EndKind::Until => {
                ui.add(
                    egui::TextEdit::singleline(&mut draft.until)
                        .desired_width(150.0)
                        .hint_text("YYYY-MM-DD HH:MM"),
                );
            }
        }
    });
    ui.horizontal(|ui| {
        ui.label("Zone");
        ui.add(
            egui::TextEdit::singleline(&mut draft.zone)
                .desired_width(190.0)
                .hint_text(format!("{} (the core host's)", form.default_zone.name)),
        );
    });
    let input = match draft.repeat(form.default_zone, now) {
        Ok(input) => input,
        Err(problem) => {
            draft.last_input = None;
            problem_line(ui, &problem);
            return None;
        }
    };
    let time = ui.input(|i| i.time);
    if draft.last_input.as_ref() != Some(&input) {
        draft.last_input = Some(input.clone());
        draft.changed_at = time;
    }
    let Some(reading) = form.model.preview_for(&input) else {
        if debounce_elapsed(draft.changed_at, time) {
            effects.push(Effect::Reminder(Intent::Preview(
                form.target.clone(),
                input,
            )));
        } else {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_secs_f64(DEBOUNCE_SECS));
        }
        note(ui, "Reading the rule…", false);
        return None;
    };
    match reading {
        Ok(preview @ ReminderSchedulePreview::Valid { .. }) => {
            valid_lines(ui, preview);
            Some(ReminderTiming::Repeat {
                rule: input.rule,
                timezone: input.timezone,
                end: input.end,
            })
        }
        Ok(ReminderSchedulePreview::Invalid { message, .. }) | Err(message) => {
            note(ui, message, true);
            None
        }
    }
}

fn valid_lines(ui: &mut Ui, preview: &ReminderSchedulePreview) {
    let ReminderSchedulePreview::Valid {
        rule,
        timezone,
        zone_origin,
        occurrences,
        upcoming,
        last,
        ..
    } = preview
    else {
        return;
    };
    let zone = timezone.as_deref();
    let times = if *occurrences == 1 { "time" } else { "times" };
    ui.label(egui::RichText::new(format!("✓ {rule} · {occurrences} {times}")).strong());
    let listed = upcoming
        .iter()
        .map(|at| format_instant(*at, zone, SHOWN))
        .collect::<Vec<_>>()
        .join(" · ");
    let more = if (*occurrences as usize) > upcoming.len() {
        format!(" … last {}", format_instant(*last, zone, SHOWN))
    } else {
        String::new()
    };
    note(ui, &format!("Next {listed}{more}"), false);
    match (zone, zone_origin) {
        (Some(zone), Some(conversation::ReminderZoneOrigin::UtcFallback)) => note(
            ui,
            &format!("Zone {zone}: the core host's own zone could not be read, so UTC is used"),
            true,
        ),
        (Some(zone), Some(conversation::ReminderZoneOrigin::Host)) => {
            note(ui, &format!("Zone {zone} (the core host's)"), false);
        }
        (Some(zone), _) => note(ui, &format!("Zone {zone}"), false),
        (None, _) => note(ui, "Times in your local time", false),
    }
}

fn problem_line(ui: &mut Ui, problem: &Problem) {
    match problem {
        Problem::Incomplete(hint) => note(ui, hint, false),
        Problem::Invalid(message) => note(ui, message, true),
    }
}

fn note(ui: &mut Ui, text: &str, warn: bool) {
    let text = egui::RichText::new(text).small();
    if warn {
        ui.colored_label(ui.visuals().warn_fg_color, text);
    } else {
        ui.label(text.weak());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_zone() -> conversation::ReminderDefaultZone {
        conversation::ReminderDefaultZone {
            name: "Asia/Tokyo".into(),
            origin: conversation::ReminderZoneOrigin::Host,
        }
    }

    fn at(text: &str) -> DateTime<Local> {
        Local
            .from_local_datetime(&NaiveDateTime::parse_from_str(text, LOCAL_INPUT).unwrap())
            .single()
            .unwrap()
    }

    fn input(draft: &Draft, now: DateTime<Local>) -> PreviewInput {
        draft.repeat(&default_zone(), now).ok().unwrap()
    }

    #[test]
    fn an_unfinished_rule_asks_for_more_and_a_finished_one_is_handed_to_the_core_as_typed() {
        let now = at("2030-01-15 14:20");
        let mut draft = Draft {
            mode: Mode::Repeat,
            ..Draft::default()
        };
        assert!(matches!(
            draft.repeat(&default_zone(), now),
            Err(Problem::Incomplete(_))
        ));
        draft.rule = "  0 9 * * 1-5 ".into();
        // The core normalizes; the form sends what was typed and never reads the rule.
        assert_eq!(
            input(&draft, now),
            PreviewInput {
                rule: "0 9 * * 1-5".into(),
                timezone: None,
                end: ReminderEnd::Count { count: 10 },
            }
        );
        draft.zone = " Europe/Paris ".into();
        draft.count = "abc".into();
        assert!(matches!(
            draft.repeat(&default_zone(), now),
            Err(Problem::Invalid(_))
        ));
        draft.count = "6".into();
        assert_eq!(input(&draft, now).timezone.as_deref(), Some("Europe/Paris"));
    }

    #[test]
    fn an_until_time_is_read_in_the_zone_the_rule_runs_in() {
        let now = at("2030-01-15 14:20");
        let mut draft = Draft {
            mode: Mode::Repeat,
            rule: "Mon-Fri 09:00".into(),
            end: EndKind::Until,
            until: "2031-03-31 10:00".into(),
            ..Draft::default()
        };
        // A weekday rule follows the core host's zone, not this computer's.
        let ReminderEnd::Until { until } = input(&draft, now).end else {
            panic!("an until end")
        };
        let tokyo = chrono_tz::Asia::Tokyo
            .with_ymd_and_hms(2031, 3, 31, 10, 0, 0)
            .unwrap();
        assert_eq!(
            i64::try_from(until.get()).unwrap(),
            tokyo.timestamp_millis()
        );
        draft.zone = "America/New_York".into();
        let ReminderEnd::Until { until: new_york } = input(&draft, now).end else {
            panic!("an until end")
        };
        assert_ne!(new_york, until);
        // An interval has no zone and follows this computer's clock.
        draft.rule = "every 3h".into();
        draft.zone.clear();
        let ReminderEnd::Until { until: local } = input(&draft, now).end else {
            panic!("an until end")
        };
        assert_eq!(
            i64::try_from(local.get()).unwrap(),
            at("2031-03-31 10:00").timestamp_millis()
        );
        draft.until = "2020-01-01 00:00".into();
        assert!(matches!(
            draft.repeat(&default_zone(), now),
            Err(Problem::Invalid(_))
        ));
    }

    #[test]
    fn a_single_time_must_be_between_five_minutes_and_180_days_ahead() {
        let now = at("2030-01-15 14:20");
        let mut draft = Draft::default();
        for (text, ok) in [
            ("2030-01-15 14:24", false),
            ("2030-01-15 14:25", true),
            ("2030-07-10 14:20", true),
            ("2030-07-20 14:20", false),
            ("soon", false),
        ] {
            draft.when = text.into();
            assert_eq!(draft.once(now).is_ok(), ok, "{text}");
        }
    }

    #[test]
    fn a_registration_read_back_fills_the_form_and_asks_for_a_new_time_when_it_has_passed() {
        let now = at("2030-01-15 14:20");
        let template = |timing| conversation::ReminderTemplate {
            id: workbench_protocol::ids::ReminderId::new("series-1").unwrap(),
            active: true,
            creator: conversation::ReminderCreator::Human,
            body: "Check CI".into(),
            timing,
            zone_origin: Some(conversation::ReminderZoneOrigin::Host),
        };
        let future = |text: &str| Clock::Local.parse(text).unwrap();
        let repeat = |end| ReminderTiming::Repeat {
            rule: "Mon-Fri 09:00".into(),
            timezone: Some("Asia/Tokyo".into()),
            end,
        };
        let draft = Draft::from_template(
            &template(repeat(ReminderEnd::Count { count: 6 })),
            &default_zone(),
            now,
        );
        assert_eq!(
            (draft.mode, draft.rule.as_str(), draft.zone.as_str()),
            (Mode::Repeat, "Mon-Fri 09:00", "Asia/Tokyo")
        );
        assert_eq!(
            (draft.body.as_str(), draft.count.as_str()),
            ("Check CI", "6")
        );
        let past = Draft::from_template(
            &template(repeat(ReminderEnd::Until {
                until: future("2020-01-01 00:00"),
            })),
            &default_zone(),
            now,
        );
        assert!(past.until.is_empty() && past.end == EndKind::Until && past.notice.is_some());
        let later = Draft::from_template(
            &template(repeat(ReminderEnd::Until {
                until: future("2030-03-04 18:30"),
            })),
            &default_zone(),
            now,
        );
        assert!(!later.until.is_empty() && later.notice.is_none());
        let once = Draft::from_template(
            &template(ReminderTiming::Once {
                due_at: future("2020-01-01 00:00"),
            }),
            &default_zone(),
            now,
        );
        assert!(once.mode == Mode::Once && once.when.is_empty() && once.notice.is_some());
    }

    #[test]
    fn an_end_that_was_not_edited_is_registered_again_to_the_millisecond() {
        let now = at("2030-01-15 14:20");
        let exact =
            UnixMillis(u64::try_from(at("2030-03-04 18:30").timestamp_millis()).unwrap() + 45_000);
        let template = conversation::ReminderTemplate {
            id: workbench_protocol::ids::ReminderId::new("series-1").unwrap(),
            active: true,
            creator: conversation::ReminderCreator::Human,
            body: "Check CI".into(),
            timing: ReminderTiming::Repeat {
                rule: "every 3h".into(),
                timezone: None,
                end: ReminderEnd::Until { until: exact },
            },
            zone_origin: None,
        };
        let mut draft = Draft::from_template(&template, &default_zone(), now);
        assert_eq!(draft.until, "2030-03-04 18:30", "shown to the minute");
        assert_eq!(input(&draft, now).end, ReminderEnd::Until { until: exact });
        // Typing the same text again is not an edit; a different one is.
        draft.until = "2030-03-04 18:31".into();
        let ReminderEnd::Until { until } = input(&draft, now).end else {
            panic!("an until end")
        };
        assert_eq!(until.get() % 60_000, 0);
        assert_ne!(until, exact);
        // The same text read in another clock is another time.
        draft.until = "2030-03-04 18:30".into();
        draft.rule = "Mon-Fri 09:00".into();
        let ReminderEnd::Until { until } = input(&draft, now).end else {
            panic!("an until end")
        };
        assert_eq!(until.get() % 60_000, 0);
    }
}
