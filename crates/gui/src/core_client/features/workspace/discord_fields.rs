//! The fields of the Discord form: the intake thread, the conversation work is handed off to, and
//! every guild with its parent channels (issue #1413, ADR 0049 §1, mocks ①〜③ and ⑦).
//!
//! Drawing only edits the [`Fields`] the form keeps as a draft. What is listed in a picker is
//! convenience, never authority: the core checks the intake thread, the hand-off conversation and
//! every ID again when the draft is saved.
use egui::Ui;
use workbench_protocol::namespaces::settings::{
    DiscordChannelHint, DiscordGuildHint, DiscordRoleChoice, MAX_CHANNELS, MAX_GUILDS,
};

use super::discord_form::{ChannelFields, Fields, GuildFields, ThreadChoice};
use crate::theme::icons;
use crate::theme::text::{muted, section, semibold};
use crate::theme::tokens::{SP_1, SP_2, palette};
use crate::theme::widgets::{ghost_icon_button, surface_frame};

/// What the field rows need besides the fields: whether they can be edited and what the pickers offer.
pub(super) struct Rows<'a> {
    pub(super) project: &'a str,
    pub(super) threads: &'a [ThreadChoice],
    /// What the core saw of the saved guilds: names, sharing, roles. Shown, never judged.
    pub(super) hints: &'a [DiscordGuildHint],
    /// The guilds the core is connected to now (a source of each is `Connected` in the latest
    /// status): only for those are the roles the core last saw offered. For any other the role is
    /// typed by its ID.
    pub(super) connected: &'a [String],
    pub(super) on: bool,
}

fn title_of(threads: &[ThreadChoice], id: &str) -> Option<String> {
    threads
        .iter()
        .find(|thread| thread.id == id)
        .map(|thread| thread.title.clone())
}

/// What a conversation is called in the hand-off picker, in the shown choice and in the question
/// before a change: its title, and its ID too only when another conversation that can be chosen
/// has the same title.
pub(super) fn hand_off_label(threads: &[ThreadChoice], id: &str) -> Option<String> {
    let chosen = threads.iter().find(|thread| thread.id == id)?;
    let twin = threads
        .iter()
        .any(|thread| thread.handable && thread.id != id && thread.title == chosen.title);
    Some(if twin {
        format!("{} ({})", chosen.title, chosen.id)
    } else {
        chosen.title.clone()
    })
}

/// A text row of the form. The label is the field's accessible name.
pub(super) fn text_row(
    ui: &mut Ui,
    label: &str,
    text: &mut String,
    enabled: bool,
    hint: &str,
) -> egui::Response {
    ui.label(muted(label));
    let response = ui
        .add_enabled(
            enabled,
            egui::TextEdit::singleline(text)
                .hint_text(hint)
                .desired_width(ui.available_width()),
        )
        .on_disabled_hover_text(label);
    let enabled_now = response.enabled();
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::TextInput, enabled_now, label));
    response
}

/// A checkbox with its explanation in a muted line under it.
fn check(
    ui: &mut Ui,
    on: bool,
    value: &mut bool,
    label: &str,
    note: Option<&str>,
) -> egui::Response {
    let response = ui.add_enabled(on, egui::Checkbox::new(value, label));
    if let Some(note) = note {
        ui.label(muted(note));
    }
    response
}

/// INTAKE THREAD: a list of the project's threads that are not archived, and the ID typed. Both
/// write the same field, and neither is trusted before the core has checked the thread.
pub(super) fn intake(ui: &mut Ui, fields: &mut Fields, rows: &Rows<'_>) {
    ui.label(section("INTAKE THREAD"));
    let shown = title_of(rows.threads, &fields.intake).unwrap_or_else(|| {
        if fields.intake.trim().is_empty() {
            "Choose a thread".to_owned()
        } else {
            fields.intake.clone()
        }
    });
    ui.add_enabled_ui(rows.on, |ui| {
        egui::ComboBox::from_id_salt(("discord-intake", rows.project))
            .selected_text(icons::with_icon(icons::CHAT_CIRCLE, &shown))
            .width(ui.available_width())
            .show_ui(ui, |ui| {
                for thread in rows.threads.iter().filter(|thread| thread.conversation) {
                    if fields.hand_off.as_deref() == Some(thread.id.as_str()) {
                        continue;
                    }
                    if ui
                        .selectable_label(fields.intake == thread.id, &thread.title)
                        .clicked()
                    {
                        fields.intake.clone_from(&thread.id);
                    }
                }
            })
            .response
            .widget_info(|| {
                egui::WidgetInfo::labeled(egui::Role::ComboBox, rows.on, "Intake thread")
            });
    });
    text_row(
        ui,
        "Thread ID",
        &mut fields.intake,
        rows.on,
        "Or paste the ID of an evorch thread",
    );
    ui.label(muted(
        "A thread of this project with no work history. Every guild and channel below reports to it.",
    ));
}

/// HAND OFF TO: the project's own conversations to choose from, or Off. The two lines under it say
/// what that conversation may see and what the intake may send back.
pub(super) fn hand_off(
    ui: &mut Ui,
    fields: &mut Fields,
    search: &mut String,
    rows: &Rows<'_>,
) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.label(section("HAND OFF TO"));
        ui.label(muted(icons::INFO))
            .on_hover_text("The intake passes posts worth working on to this conversation");
    });
    let eligible: Vec<&ThreadChoice> = rows
        .threads
        .iter()
        .filter(|thread| thread.handable && thread.id != fields.intake)
        .collect();
    let chosen = fields.hand_off.clone();
    let title = chosen.as_deref().map(|id| {
        eligible
            .iter()
            .find(|thread| thread.id == id)
            .and_then(|thread| hand_off_label(rows.threads, &thread.id))
    });
    let shown = match (&chosen, &title) {
        (None, _) => "Off".to_owned(),
        (Some(_), Some(Some(title))) => title.clone(),
        (Some(id), _) => id.clone(),
    };
    ui.add_enabled_ui(rows.on, |ui| {
        egui::ComboBox::from_id_salt(("discord-hand-off", rows.project))
            .selected_text(icons::with_icon(
                if chosen.is_some() {
                    icons::CHAT_CIRCLE
                } else {
                    icons::PROHIBIT
                },
                &shown,
            ))
            .width(ui.available_width())
            .show_ui(ui, |ui| {
                ui.add(
                    egui::TextEdit::singleline(search)
                        .hint_text("Search your conversations")
                        .desired_width(ui.available_width()),
                )
                .widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::Role::TextInput,
                        true,
                        "Search your conversations",
                    )
                });
                if ui
                    .selectable_label(chosen.is_none(), icons::with_icon(icons::PROHIBIT, "Off"))
                    .clicked()
                {
                    fields.hand_off = None;
                    changed = true;
                }
                ui.separator();
                let needle = search.trim().to_lowercase();
                for thread in &eligible {
                    if !needle.is_empty()
                        && !thread.title.to_lowercase().contains(&needle)
                        && !thread.id.to_lowercase().contains(&needle)
                    {
                        continue;
                    }
                    let name = hand_off_label(rows.threads, &thread.id)
                        .unwrap_or_else(|| thread.title.clone());
                    if ui
                        .selectable_label(chosen.as_deref() == Some(thread.id.as_str()), &name)
                        .clicked()
                    {
                        fields.hand_off = Some(thread.id.clone());
                        changed = true;
                    }
                }
            })
            .response
            .widget_info(|| {
                egui::WidgetInfo::labeled(egui::Role::ComboBox, rows.on, "Hand off to")
            });
    });
    match (&chosen, &title) {
        (Some(_), Some(Some(title))) => {
            ui.label(muted(icons::with_icon(
                icons::EYE,
                format!("{title} can open what the intake has read."),
            )));
            ui.label(muted(icons::with_icon(
                icons::ARROW_BEND_UP_LEFT,
                "The intake may reply once to the original post with the outcome.",
            )));
        }
        (Some(_), _) => {
            ui.colored_label(
                palette().ERROR_FG,
                icons::with_icon(
                    icons::X,
                    "This conversation can’t take handed-off work (not found, archived, a lane or branch, not an ordinary conversation of yours, or an intake). Choose another.",
                ),
            );
        }
        (None, _) => {}
    }
    changed
}

/// What the form says about the guilds below, once: how many author rules the binding has.
pub(super) fn author_rules(ui: &mut Ui, users: u32, roles: u32, link: impl FnOnce(&mut Ui)) {
    ui.horizontal_wrapped(|ui| {
        if users + roles > 0 {
            ui.label(muted(format!(
                "Author rules: {users} users · {roles} roles"
            )));
        } else {
            ui.label(muted("Author rules: none"));
        }
        link(ui);
    });
}

/// GUILDS: a frame per guild with its quarantine role and its parent channels, and the buttons that
/// add and remove them.
pub(super) fn guilds(ui: &mut Ui, fields: &mut Fields, rows: &Rows<'_>) {
    ui.label(section("GUILDS"));
    ui.label(muted(
        "A guild is a server the bot is invited to. Add its plain text channels under it. A channel belongs to one project only.",
    ));
    let many = fields.guilds.len() > 1;
    let channels: usize = fields.guilds.iter().map(|guild| guild.channels.len()).sum();
    let mut remove_guild = None;
    let mut before = 0;
    for (index, guild) in fields.guilds.iter_mut().enumerate() {
        let offset = before;
        before += guild.channels.len();
        ui.push_id(("discord-guild", index), |ui| {
            surface_frame(palette().SURFACE).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = SP_1;
                let hint = rows
                    .hints
                    .iter()
                    .find(|hint| hint.guild_id == guild.guild.trim());
                ui.horizontal(|ui| {
                    ui.label(semibold("Guild"));
                    if let Some(name) = hint.and_then(|hint| hint.guild_name.as_deref()) {
                        ui.label(muted(name));
                    }
                    if hint.is_some_and(|hint| hint.shared) {
                        ui.label(muted(icons::USERS_THREE)).on_hover_text(
                            "Another project uses this guild too. A role given here applies to the whole guild.",
                        );
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if rows.on && ghost_icon_button(ui, icons::TRASH, "Remove guild").clicked()
                        {
                            remove_guild = Some(index);
                        }
                    });
                });
                let before = guild.guild.trim().to_owned();
                text_row(
                    ui,
                    &numbered("Guild ID", index, many),
                    &mut guild.guild,
                    rows.on,
                    "e.g. 111111111111111111",
                );
                if guild.guild.trim() != before {
                    // Judged by the value before and after this edit, never against what was
                    // saved: going back to an earlier ID does not bring its confirmation back.
                    for channel in &mut guild.channels {
                        channel.retarget();
                    }
                }
                let connected = rows.connected.iter().any(|id| id == guild.guild.trim());
                role_row(ui, guild, hint.filter(|_| connected), index, many, rows.on);
                channels_of(ui, guild, hint, rows, (offset, channels));
            });
        });
        ui.add_space(SP_2);
    }
    if let Some(index) = remove_guild {
        fields.guilds.remove(index);
    }
    let room = fields.guilds.len() < MAX_GUILDS && channels < MAX_CHANNELS;
    if ui
        .add_enabled(
            rows.on && room,
            egui::Button::new(icons::with_icon(icons::PLUS, "Add guild")).small(),
        )
        .clicked()
    {
        fields.guilds.push(GuildFields::default());
    }
}

fn numbered(label: &str, index: usize, many: bool) -> String {
    if many {
        format!("{label} ({})", index + 1)
    } else {
        label.to_owned()
    }
}

/// The one role of the guild the intake may give and take away. Empty: none. Naming it is all that
/// is asked: nothing about the role itself is edited here. The names, colours and warnings come from
/// what the core saw when it connected; they are shown and never judged, and the role's ID stays the
/// value that is saved.
fn role_row(
    ui: &mut Ui,
    guild: &mut GuildFields,
    hint: Option<&DiscordGuildHint>,
    index: usize,
    many: bool,
    on: bool,
) {
    ui.horizontal(|ui| {
        ui.label(muted(icons::with_icon(icons::EYE_SLASH, "Quarantine role")))
            .on_hover_text("Their new posts stop reaching the intake. Not a Discord mute.");
    });
    let roles = hint.map_or(&[][..], |hint| hint.roles.as_slice());
    if roles.is_empty() {
        text_row(
            ui,
            &numbered("Quarantine role ID", index, many),
            &mut guild.role,
            on,
            "Optional: a role ID of this guild",
        );
        ui.label(muted(
            "Role names appear here once the bot is connected to this guild.",
        ));
        return;
    }
    let chosen = guild.role.trim().to_owned();
    let found = roles.iter().find(|role| role.role_id == chosen);
    let shown = match (chosen.is_empty(), found) {
        (true, _) => icons::with_icon(icons::PROHIBIT, "None"),
        (false, Some(role)) => role_label(role, roles),
        (false, None) => icons::with_icon(icons::TAG, format!("Role {chosen}")),
    };
    ui.add_enabled_ui(on, |ui| {
        egui::ComboBox::from_id_salt(("discord-quarantine-role", index))
            .selected_text(shown)
            .width(ui.available_width())
            .show_ui(ui, |ui| {
                if ui
                    .selectable_label(chosen.is_empty(), icons::with_icon(icons::PROHIBIT, "None"))
                    .clicked()
                {
                    guild.role.clear();
                }
                for role in roles {
                    let picked = role.role_id == chosen;
                    if role_option(ui, picked, role, roles).clicked() {
                        guild.role = role.role_id.clone();
                    }
                }
            })
            .response
            .widget_info(|| egui::WidgetInfo::labeled(egui::Role::ComboBox, on, "Quarantine role"));
    });
    if let Some(role) = found
        && role.powerful
    {
        ui.label(
            egui::RichText::new(icons::with_icon(
                icons::WARNING,
                "This role carries powerful permissions. It is only a warning; you can still choose it.",
            ))
            .color(palette().WARNING_FG),
        );
    }
}

/// One role of the picker's list, in the role's colour. The picked one sits on the selection fill,
/// on which no role colour can be relied on to read, so it takes the selection's text colour.
fn role_option(
    ui: &mut Ui,
    picked: bool,
    role: &DiscordRoleChoice,
    roles: &[DiscordRoleChoice],
) -> egui::Response {
    let mut text = egui::RichText::new(role_label(role, roles));
    if !picked {
        text = text.color(role_color(role));
    }
    ui.selectable_label(picked, text)
}

/// A role as a choice shows it: its name, with a warning mark when it carries powerful permissions.
/// Roles of one guild may share a name and a colour (Discord allows it), and the saved value is the
/// ID: a name that another role of the list also has is followed by the ID, so that the choice and
/// what it shows after being picked say which role it is.
fn role_label(role: &DiscordRoleChoice, roles: &[DiscordRoleChoice]) -> String {
    let shared = roles
        .iter()
        .any(|other| other.role_id != role.role_id && other.name == role.name);
    let name = if shared {
        format!("{} · {}", role.name, role.role_id)
    } else {
        role.name.clone()
    };
    if role.powerful {
        icons::with_icon(icons::WARNING, &name)
    } else {
        icons::with_icon(icons::TAG, &name)
    }
}

fn role_color(role: &DiscordRoleChoice) -> egui::Color32 {
    if role.color == 0 {
        palette().TEXT_MUTED
    } else {
        egui::Color32::from_rgb(
            ((role.color >> 16) & 0xff) as u8,
            ((role.color >> 8) & 0xff) as u8,
            (role.color & 0xff) as u8,
        )
    }
}

fn channels_of(
    ui: &mut Ui,
    guild: &mut GuildFields,
    hint: Option<&DiscordGuildHint>,
    rows: &Rows<'_>,
    (offset, total): (usize, usize),
) {
    ui.label(section("CHANNELS"));
    let many = total > 1;
    let mut remove = None;
    for (index, channel) in guild.channels.iter_mut().enumerate() {
        ui.push_id(("discord-channel", index), |ui| {
            surface_frame(palette().SURFACE_RAISED).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = SP_1;
                ui.horizontal(|ui| {
                    ui.label(muted("Channel"));
                    let seen: Option<&DiscordChannelHint> = hint.and_then(|hint| {
                        hint.channels
                            .iter()
                            .find(|seen| seen.channel_id == channel.channel.trim())
                    });
                    if let Some(name) = seen.and_then(|seen| seen.name.as_deref()) {
                        ui.label(semibold(icons::with_icon(icons::HASH, name)));
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if rows.on
                            && ghost_icon_button(ui, icons::TRASH, "Remove channel").clicked()
                        {
                            remove = Some(index);
                        }
                    });
                });
                channel_fields(ui, channel, offset + index, many, rows.on);
            });
        });
        ui.add_space(SP_1);
    }
    if let Some(index) = remove {
        guild.channels.remove(index);
    }
    if ui
        .add_enabled(
            rows.on && total < MAX_CHANNELS,
            egui::Button::new(icons::with_icon(icons::PLUS, "Add channel")).small(),
        )
        .clicked()
    {
        guild.channels.push(ChannelFields::default());
    }
}

fn channel_fields(ui: &mut Ui, channel: &mut ChannelFields, index: usize, many: bool, on: bool) {
    let before = channel.channel.trim().to_owned();
    text_row(
        ui,
        &numbered("Channel ID", index, many),
        &mut channel.channel,
        on,
        "A plain text channel of that guild",
    );
    if channel.channel.trim() != before {
        channel.retarget();
    }
    check(
        ui,
        on,
        &mut channel.consent,
        "The channel is dedicated and announced, MESSAGE_CONTENT is on, and I accept that text the intake reads is sent to my model provider (fallback included).",
        Some("Required before Enabled can be turned on."),
    );
    check(
        ui,
        on,
        &mut channel.auto,
        "Reply automatically in this channel",
        Some(
            "Off: every reply waits for your approval. At most 3 automatic replies per 10 minutes for this channel and its threads together.",
        ),
    );
    check(
        ui,
        on,
        &mut channel.discover,
        "Find new public threads in this channel. The people who post in them are told that evorch may read them and send that text to my model provider.",
        Some(
            "The intake is told only a new thread’s title and its creator’s top role: no message text, no count. It can read one short overview, then decides whether to subscribe. Private threads, forums and media channels are never read.",
        ),
    );
    check(
        ui,
        on,
        &mut channel.thread_auto,
        "Reply automatically in subscribed threads",
        Some(
            "Set apart from the channel’s own switch. Off: every reply in a thread waits for your approval. Counts toward the same 3 per 10 minutes. Nothing is sent to a thread that is not subscribed.",
        ),
    );
}

#[cfg(test)]
mod tests {
    use egui_kittest::kittest::Queryable as _;
    use workbench_protocol::namespaces::settings::DiscordRoleChoice;

    use super::{role_color, role_option};
    use crate::theme::style::{
        ThemePreset, install_preset,
        tests::{contrast_ratio, drawn_colors},
    };

    // Given: roles with no colour, a dark one and a light one, in every preset
    // When: each is listed as the picked one, at rest, hovered and focused
    // Then: its name reads at 4.5:1 on what is painted under it; one that is not picked keeps its
    // role's colour
    #[test]
    fn a_picked_role_is_readable_whatever_its_colour_in_every_preset() {
        for preset in ThemePreset::ALL {
            for (name, color) in [("Plain", 0), ("Dark", 0x0020_6694), ("Light", 0x002e_cc71)] {
                for picked in [true, false] {
                    let role = DiscordRoleChoice {
                        role_id: "1".into(),
                        name: name.into(),
                        color,
                        powerful: false,
                    };
                    let drawn = role.clone();
                    let mut harness = egui_kittest::Harness::builder()
                        .allow_missing_glyphs()
                        .build_ui(move |ui| {
                            install_preset(ui.ctx(), preset);
                            role_option(ui, picked, &drawn, std::slice::from_ref(&drawn));
                        });
                    for state in ["at rest", "hovered", "focused"] {
                        let option = harness.get_by_label_contains(name);
                        match state {
                            "hovered" => option.hover(),
                            "focused" => option.focus(),
                            _ => {}
                        }
                        harness.run_steps(3);
                        // The list is a popup, drawn over the window fill.
                        let (text, under) = drawn_colors(&harness, name, preset.palette().OVERLAY);
                        if picked {
                            let ratio = contrast_ratio(text, under);
                            assert!(ratio >= 4.5, "{preset:?} {name} {state}: {ratio}");
                        } else {
                            // Installed by the harness, so the colourless role is this preset's.
                            assert_eq!(text, role_color(&role), "{preset:?} {name} {state}");
                        }
                    }
                }
            }
        }
    }
}
