#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(not(windows))]
fn main() {
    eprintln!("The Windows GUI requires Windows.");
}

#[cfg(windows)]
fn main() -> eframe::Result {
    eframe::run_native(
        "evorch",
        eframe::NativeOptions {
            viewport: eframe::egui::ViewportBuilder::default()
                .with_inner_size([860.0, 680.0])
                .with_min_inner_size([490.0, 360.0]),
            ..Default::default()
        },
        Box::new(|cc| {
            desktop::fonts(&cc.egui_ctx);
            Ok(Box::new(desktop::Window::default()))
        }),
    )
}

#[cfg(windows)]
mod desktop {
    use eframe::egui;
    use evorch_windows::{Response, selection::Proposal};
    use std::sync::mpsc::{Receiver, TryRecvError, channel};

    pub fn fonts(ctx: &egui::Context) {
        let Some(root) = std::env::var_os("WINDIR") else {
            return;
        };
        let dir = std::path::PathBuf::from(root).join("Fonts");
        for file in ["YuGothR.ttc", "meiryo.ttc", "msgothic.ttc"] {
            if let Ok(bytes) = std::fs::read(dir.join(file)) {
                let mut fonts = egui::FontDefinitions::default();
                fonts
                    .font_data
                    .insert("Japanese".into(), egui::FontData::from_owned(bytes).into());
                for family in fonts.families.values_mut() {
                    family.push("Japanese".into());
                }
                ctx.set_fonts(fonts);
                break;
            }
        }
    }

    pub struct Window {
        project: String,
        model: String,
        prompt: String,
        role: &'static str,
        answer: String,
        thread: String,
        file: String,
        proposal: Option<Proposal>,
        pending: Option<Receiver<Result<Response, String>>>,
    }
    impl Default for Window {
        fn default() -> Self {
            Self {
                model: std::env::var("EVORCH_MODEL").unwrap_or_default(),
                project: std::env::current_dir()
                    .unwrap_or_default()
                    .display()
                    .to_string(),
                prompt: String::new(),
                role: "orchestrator",
                answer: String::new(),
                thread: String::new(),
                file: String::new(),
                proposal: None,
                pending: None,
            }
        }
    }
    impl Window {
        fn clear_selection(&mut self) {
            self.file.clear();
            self.proposal = None;
        }
        fn new_thread(&mut self) {
            self.thread.clear();
            self.prompt.clear();
            self.clear_selection();
            self.answer.clear();
        }
    }
    impl eframe::App for Window {
        fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
            if let Some(rx) = &self.pending {
                match rx.try_recv() {
                    Ok(text) => {
                        match text {
                            Ok(Response {
                                thread: id,
                                answer,
                                proposal,
                            }) => {
                                self.proposal = proposal;
                                self.thread = id;
                                self.answer = answer;
                            }
                            Err(error) => self.answer = error,
                        }
                        self.pending = None;
                    }
                    Err(TryRecvError::Disconnected) => {
                        self.answer = "Core disconnected".into();
                        self.pending = None;
                    }
                    Err(TryRecvError::Empty) => {}
                }
            }
            egui::CentralPanel::default().show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| self.content(ui));
            });
        }
    }

    impl Window {
        fn content(&mut self, ui: &mut egui::Ui) {
            ui.heading("evorch");
            ui.label("Windows preview   •   Local inference");
            ui.separator();
            ui.add_enabled_ui(self.pending.is_none(), |ui| {
                ui.label("Local model");
                ui.add(
                    egui::TextEdit::singleline(&mut self.model)
                        .hint_text("Model name from ollama list")
                        .desired_width(f32::INFINITY),
                );
                ui.label("Project directory");
                if ui
                    .add(egui::TextEdit::singleline(&mut self.project).desired_width(f32::INFINITY))
                    .changed()
                {
                    self.new_thread();
                }
                egui::ComboBox::new("role", "Role")
                    .selected_text(self.role)
                    .show_ui(ui, |ui| {
                        for role in [
                            "orchestrator",
                            "worker",
                            "planner",
                            "explorer",
                            "reviewer",
                            "advisor",
                            "web_researcher",
                        ] {
                            ui.selectable_value(&mut self.role, role, role);
                        }
                    });
                ui.horizontal(|ui| {
                    ui.label("Thread");
                    if ui
                        .add(
                            egui::TextEdit::singleline(&mut self.thread)
                                .hint_text("Empty starts a new thread")
                                .desired_width(320.0),
                        )
                        .changed()
                    {
                        self.clear_selection();
                    }
                    if ui.button("New thread").clicked() {
                        self.new_thread();
                    }
                });
                ui.label(
                    "History is saved locally. Keep the same project, model and role to continue.",
                );
                ui.label("Optional project file   ·   Sent to the model and saved in history");
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut self.file)
                            .hint_text("Relative path, e.g. src/main.rs")
                            .desired_width(f32::INFINITY),
                    )
                    .changed()
                {
                    self.proposal = None;
                }
                ui.label("Prompt   ·   Use Worker to propose an edit for review.");
                ui.add(
                    egui::TextEdit::multiline(&mut self.prompt)
                        .desired_rows(6)
                        .desired_width(f32::INFINITY),
                );
                if ui
                    .add_enabled(
                        !self.prompt.trim().is_empty() && !self.model.trim().is_empty(),
                        egui::Button::new("Run"),
                    )
                    .clicked()
                {
                    let mut args = vec![
                        "run".into(),
                        "--project".into(),
                        self.project.clone(),
                        "--role".into(),
                        self.role.into(),
                        "--prompt".into(),
                        self.prompt.clone(),
                    ];
                    self.proposal = None;
                    if !self.file.is_empty() {
                        args.splice(1..1, ["--file".into(), self.file.clone()]);
                    }
                    if !self.thread.trim().is_empty() {
                        args.extend(["--thread".into(), self.thread.trim().to_owned()]);
                    }
                    self.answer.clear();
                    let (tx, rx) = channel();
                    self.pending = Some(rx);
                    let model = self.model.trim().to_string();
                    let ctx = ui.ctx().clone();
                    std::thread::spawn(move || {
                        let result = evorch_windows::run(args, Some(model))
                            .map_err(|e| format!("Error: {e}"));
                        let _ = tx.send(result);
                        ctx.request_repaint();
                    });
                }
            });
            ui.separator();
            if self.pending.is_some() {
                ui.spinner();
                ui.label("Waiting for Core…");
            } else {
                ui.add(egui::Label::new(&self.answer).selectable(true).wrap());
                if let Some(change) = &self.proposal {
                    ui.separator();
                    ui.heading("Review proposed file");
                    ui.label(change.path().display().to_string());
                    ui.monospace(change.text());
                    if ui.button("Apply reviewed update").clicked() {
                        let change = self.proposal.take().unwrap();
                        let status = match change.apply() {
                            Ok(()) => "Saved the reviewed file.".to_string(),
                            Err(e) => format!("Update failed: {e}"),
                        };
                        self.answer.push_str(&format!("\n\n{status}"));
                    } else if ui.button("Discard").clicked() {
                        self.proposal = None;
                    }
                }
            }
        }
    }
}
