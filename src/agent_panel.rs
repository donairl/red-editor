//! The Agent panel on the right of the window: the transcript of an ACP
//! session, a prompt box with Send / Stop, and the controls to start a new
//! session or restart the agent. The protocol lives in `crate::acp`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui;
use egui_commonmark::{CommonMarkCache, CommonMarkViewer};

use crate::acp::client::{Client, Phase};
use crate::agent_cards::{self, CardAction};
use crate::acp::context::{self, Chip};
use crate::acp::model::{Entry, Notice};
use crate::palette::{self, Item};
use crate::acp::terminals::Terminals;
use crate::acp::transport::AgentProcess;
use crate::agent_settings::CommandError;
use crate::app::TextEditorApp;
use crate::i18n::I18n;

/// Stderr lines shown under "Agent log".
const LOG_LINES: usize = 200;

/// Why there is no agent to talk to.
#[derive(Clone, Debug, PartialEq)]
pub enum StartError {
    NoCommand,
    UnclosedQuote,
    NoFolder,
    NotFound(String),
    Io(String),
}

#[derive(Default)]
pub struct AgentPanel {
    pub client: Option<Client>,
    pub start_error: Option<StartError>,
    pub input: String,
    /// Files the agent wrote through the editor; only the unsaved ones are
    /// kept (see `agent_unsaved_paths`).
    pub edits: Vec<std::path::PathBuf>,
    /// Files and selections attached to the next prompt.
    pub chips: Vec<Chip>,
    /// The `@` file picker, when open.
    picker: Option<Picker>,
    /// Translation key of a one-line message under the prompt.
    note: Option<&'static str>,
    show_log: bool,
    markdown: CommonMarkCache,
    /// Another folder was opened while an agent ran: start it again there
    /// on the next frame (`poll_agent` has the context it needs).
    restart_in_new_folder: bool,
    /// Previously sent prompts, oldest first.
    prompt_history: Vec<String>,
    /// Index into `prompt_history` while browsing with Up/Down.
    history_cursor: Option<usize>,
    /// Unsent draft saved when entering prompt history.
    history_draft: String,
}

/// The `@` file picker: a query over the workspace's files.
#[derive(Default)]
struct Picker {
    query: String,
    selected: usize,
    /// Set on the frame it opens, to focus the query.
    fresh: bool,
}

/// Rows of the picker's list.
const PICKER_ROWS: usize = 8;

impl AgentPanel {
    pub(crate) fn picker_is_open(&self) -> bool {
        self.picker.is_some()
    }

    /// Attaches a chip unless the same one is there already.
    fn add_chip(&mut self, chip: Chip) {
        if !self.chips.contains(&chip) {
            self.chips.push(chip);
        }
    }

    fn remove_chip(&mut self, index: usize) {
        if index < self.chips.len() {
            self.chips.remove(index);
        }
    }

    fn record_history(&mut self, prompt: &str) {
        let trimmed = prompt.trim();
        if !trimmed.is_empty() && self.prompt_history.last().map(String::as_str) != Some(trimmed) {
            self.prompt_history.push(trimmed.to_owned());
        }
        self.history_cursor = None;
        self.history_draft.clear();
    }

    fn step_history(&mut self, older: bool) {
        if self.prompt_history.is_empty() {
            return;
        }
        if older {
            let next = match self.history_cursor {
                None => {
                    self.history_draft = self.input.clone();
                    self.prompt_history.len() - 1
                }
                Some(i) => i.saturating_sub(1),
            };
            self.history_cursor = Some(next);
            self.input = self.prompt_history[next].clone();
        } else if let Some(i) = self.history_cursor {
            if i + 1 < self.prompt_history.len() {
                let next = i + 1;
                self.history_cursor = Some(next);
                self.input = self.prompt_history[next].clone();
            } else {
                self.history_cursor = None;
                self.input = std::mem::take(&mut self.history_draft);
            }
        }
    }
}

/// What a click in the panel asks the app to do after drawing.
#[derive(Default)]
struct Clicks {
    close: bool,
    restart: bool,
    new_session: bool,
    send: bool,
    stop: bool,
    open_settings: bool,
    open_folder: bool,
    save_all: bool,
    revert_all: bool,
    sign_in: Option<String>,
    card: Option<CardAction>,
    open_picker: bool,
    close_picker: bool,
    pick: Option<PathBuf>,
    remove_chip: Option<usize>,
    history_step: Option<bool>,
    set_mode: Option<String>,
    insert_command: Option<String>,
}

impl TextEditorApp {
    pub fn toggle_agent_panel(&mut self, ctx: &egui::Context) {
        self.show_agent = !self.show_agent;
        if self.show_agent {
            if self.agent.client.is_none() {
                self.start_agent(ctx);
            }
            ctx.memory_mut(|m| m.request_focus(input_id()));
        } else {
            self.editor_request.focus = true;
        }
    }

    /// Starts (or restarts) the agent from Settings, in the workspace folder.
    pub fn start_agent(&mut self, ctx: &egui::Context) {
        // Dropping the old client cancels its turn and kills its process.
        self.agent.client = None;
        self.agent.start_error = None;
        let (program, args) = match self.agent_settings.program_and_args() {
            Ok(command) => command,
            Err(CommandError::Empty) => {
                self.agent.start_error = Some(StartError::NoCommand);
                return;
            }
            Err(CommandError::UnclosedQuote) => {
                self.agent.start_error = Some(StartError::UnclosedQuote);
                return;
            }
        };
        let root = self
            .explorer
            .as_ref()
            .map(|e| e.root().to_path_buf())
            .or_else(|| {
                self.active_tab()
                    .current_path
                    .as_deref()
                    .and_then(Path::parent)
                    .filter(|p| p.is_dir())
                    .map(Path::to_path_buf)
            })
            .or_else(|| std::env::current_dir().ok());
        let Some(root) = root else {
            self.agent.start_error = Some(StartError::NoFolder);
            return;
        };
        let repaint = ctx.clone();
        let waker = Arc::new(move || repaint.request_repaint());
        match AgentProcess::spawn(&program, &args, &root, waker) {
            Ok((conn, process)) => {
                self.agent.client = Some(Client::new(conn, Some(process), root, Instant::now()));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.agent.start_error = Some(StartError::NotFound(program));
            }
            Err(error) => self.agent.start_error = Some(StartError::Io(error.to_string())),
        }
    }

    /// A fresh conversation: a new session on the running agent, or a new
    /// agent when it cannot take one.
    pub fn new_agent_session(&mut self, ctx: &egui::Context) {
        match &mut self.agent.client {
            Some(client) if client.can_start_session() => client.new_session(Instant::now()),
            _ => self.start_agent(ctx),
        }
        self.show_agent = true;
        ctx.memory_mut(|m| m.request_focus(input_id()));
    }

    /// Opens a file the agent named in a tool call, at its line. A relative
    /// path is taken from the workspace folder.
    pub fn open_agent_location(&mut self, path: std::path::PathBuf, line: Option<u32>) {
        let path = if path.is_relative()
            && let Some(root) = self.explorer.as_ref().map(|e| e.root())
        {
            root.join(path)
        } else {
            path
        };
        self.open_file_in_tab(path.clone());
        if let Some(line) = line
            && self.active_tab().current_path.as_ref() == Some(&path)
        {
            self.goto_line(line as usize);
        }
    }

    /// Called by `open_folder` before the workspace changes to `folder`. The
    /// agent's process, fs bounds and terminals all live in the folder it
    /// was started in, so a running agent (or one that failed to start) is
    /// stopped now and started again in the new folder on the next frame.
    /// Reopening the same folder, or an agent never started, is left alone.
    pub(crate) fn agent_workspace_changing(&mut self, folder: &std::path::Path) {
        let same = self.explorer.as_ref().is_some_and(|e| e.root() == folder);
        let started = self.agent.client.is_some() || self.agent.start_error.is_some();
        if same || !started {
            return;
        }
        // Dropping the client cancels its turn and kills its process.
        self.agent.client = None;
        self.agent.start_error = None;
        self.agent.chips.clear();
        self.agent.picker = None;
        self.agent.note = None;
        self.agent.restart_in_new_folder = true;
    }

    /// Once per frame, shown or not: the agent keeps working while hidden.
    pub(crate) fn poll_agent(&mut self, ctx: &egui::Context) {
        if std::mem::take(&mut self.agent.restart_in_new_folder) {
            self.start_agent(ctx);
        }
        if let Some(client) = &mut self.agent.client {
            let now = Instant::now();
            client.poll(now);
        }
        // Answered here, on the UI thread, where the tabs are.
        self.serve_agent_fs();
        if let Some(client) = &mut self.agent.client {
            let now = Instant::now();
            if client.wants_repaint(now) {
                ctx.request_repaint_after(Duration::from_millis(100));
            } else if !client.is_finished() {
                // Notice a child that ends without a word (a process it
                // started still holds its pipes) even while the app idles.
                ctx.request_repaint_after(Duration::from_millis(500));
            }
        }
    }

    pub(crate) fn show_agent_panel(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let mut clicks = Clicks::default();
        let unsaved = self.agent_unsaved_paths();
        let (picker_items, indexing) = self.picker_items(&ctx);
        let i18n = &self.i18n;
        let AgentPanel { client, start_error, input, show_log, markdown, edits: _, chips, picker, note, restart_in_new_folder: _, prompt_history: _, history_cursor, history_draft: _ } =
            &mut self.agent;
        egui::Panel::right("agent_panel")
            .resizable(true)
            .default_size(380.0)
            .min_size(260.0)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.strong(i18n.t("activity.agent"));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        clicks.close = ui.small_button("✕").on_hover_text(i18n.t("agent.close")).clicked();
                        clicks.restart =
                            ui.small_button("⟲").on_hover_text(i18n.t("agent.restart")).clicked();
                        clicks.open_settings |= ui
                            .small_button("⚙")
                            .on_hover_text(i18n.t("agent.open_settings"))
                            .clicked();
                        clicks.new_session =
                            ui.small_button("+").on_hover_text(i18n.t("agent.new_session")).clicked();
                        if client.is_some() {
                            ui.toggle_value(show_log, i18n.t("agent.show_log"));
                        }
                        if !unsaved.is_empty() {
                            clicks.save_all = ui
                                .small_button(i18n.t("agent.save_all"))
                                .on_hover_text(i18n.t("agent.save_all_hint"))
                                .clicked();
                            clicks.revert_all = ui
                                .small_button(i18n.t("agent.revert_all"))
                                .clicked();
                        }
                    });
                });
                ui.separator();

                if let Some(error) = start_error {
                    let message = match error {
                        StartError::NoCommand => i18n.t("agent.no_command").to_owned(),
                        StartError::UnclosedQuote => i18n.t("agent.unclosed_quote").to_owned(),
                        StartError::NoFolder => i18n.t("agent.no_folder").to_owned(),
                        StartError::NotFound(program) => {
                            i18n.tf("agent.not_found", &[("program", program)])
                        }
                        StartError::Io(error) => i18n.tf("agent.start_failed", &[("error", error)]),
                    };
                    ui.add_space(4.0);
                    egui::Frame::new()
                        .fill(ui.visuals().faint_bg_color)
                        .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
                        .corner_radius(6)
                        .inner_margin(10)
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.add(egui::Label::new(message).wrap());
                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                if matches!(error, StartError::NoFolder) {
                                    clicks.open_folder = ui.button(i18n.t("agent.open_folder")).clicked();
                                } else {
                                    clicks.open_settings = ui.button(i18n.t("agent.open_settings")).clicked();
                                }
                                clicks.restart |= ui.button(i18n.t("agent.restart")).clicked();
                            });
                        });
                    return;
                }
                // Restored open from the last run: nothing started yet.
                let Some(client) = client else {
                    ui.add_space(4.0);
                    egui::Frame::new()
                        .fill(ui.visuals().faint_bg_color)
                        .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
                        .corner_radius(6)
                        .inner_margin(10)
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            clicks.restart |= ui.button(i18n.t("agent.restart")).clicked();
                        });
                    return;
                };

                // Bottom up: the prompt box first, then the transcript fills
                // what is left above it.
                ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                    let has_content = !input.trim().is_empty() || !chips.is_empty();
                    let focused = ui.memory(|m| m.has_focus(input_id()));
                    let border_stroke = if focused {
                        egui::Stroke::new(1.0, crate::theme::active(ui.ctx()).sidebar.accent)
                    } else {
                        ui.visuals().widgets.noninteractive.bg_stroke
                    };
                    egui::Frame::new()
                        .fill(ui.visuals().extreme_bg_color)
                        .stroke(border_stroke)
                        .corner_radius(8)
                        .inner_margin(8)
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                                if !chips.is_empty() {
                                    ui.horizontal_wrapped(|ui| {
                                        for (i, chip) in chips.iter().enumerate() {
                                            egui::Frame::new()
                                                .fill(ui.visuals().faint_bg_color)
                                                .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
                                                .corner_radius(10)
                                                .inner_margin(egui::Margin::symmetric(6, 2))
                                                .show(ui, |ui| {
                                                    ui.label(chip.label())
                                                        .on_hover_text(chip.path.display().to_string());
                                                    if ui
                                                        .small_button("✕")
                                                        .on_hover_text(i18n.t("agent.remove_context"))
                                                        .clicked()
                                                    {
                                                        clicks.remove_chip = Some(i);
                                                    }
                                                });
                                        }
                                    });
                                    ui.add_space(4.0);
                                }
                                // Enter sends, Shift+Enter is a newline: take the plain
                                // Enter out of the input before the text box sees it.
                                if focused && client.phase == Phase::Ready && has_content {
                                    clicks.send |= ui.input_mut(|i| {
                                        let before = i.events.len();
                                        i.events.retain(|event| {
                                            !matches!(event, egui::Event::Key { key: egui::Key::Enter, pressed: true, modifiers, .. }
                                                if !modifiers.shift)
                                        });
                                        i.events.len() != before
                                    });
                                }
                                if focused && !input.contains('\n') {
                                    if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp)) {
                                        clicks.history_step = Some(true);
                                    } else if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown)) {
                                        clicks.history_step = Some(false);
                                    }
                                }
                                let response = ui.add(
                                    egui::TextEdit::multiline(input)
                                        .id(input_id())
                                        .frame(egui::Frame::NONE)
                                        .hint_text(i18n.t("agent.placeholder"))
                                        .desired_rows(3)
                                        .desired_width(f32::INFINITY),
                                );
                                // Typing `@` (at the start or after a space) opens the
                                // picker instead. Any manual edit exits history browsing.
                                if response.changed() {
                                    *history_cursor = None;
                                    if take_trailing_at(input) {
                                        clicks.open_picker = true;
                                    }
                                }
                                ui.add_space(4.0);
                                ui.horizontal(|ui| {
                                    clicks.open_picker |= ui
                                        .small_button("@")
                                        .on_hover_text(i18n.t("agent.attach_file"))
                                        .clicked();
                                    if !client.commands.is_empty() {
                                        ui.menu_button("/", |ui| {
                                            for cmd in &client.commands {
                                                let row = ui
                                                    .button(format!("/{}", cmd.name))
                                                    .on_hover_text(&cmd.description);
                                                if row.clicked() {
                                                    clicks.insert_command = Some(cmd.name.clone());
                                                    ui.close();
                                                }
                                            }
                                        });
                                    }
                                    if !client.modes.is_empty() {
                                        let current_id = client.current_mode.as_deref().unwrap_or("");
                                        let current_name = client
                                            .modes
                                            .iter()
                                            .find(|m| m.id == current_id)
                                            .map_or(current_id, |m| m.name.as_str());
                                        ui.add_enabled_ui(client.phase == Phase::Ready, |ui| {
                                            egui::ComboBox::from_id_salt("agent_mode")
                                                .selected_text(current_name)
                                                .show_ui(ui, |ui| {
                                                    for mode in &client.modes {
                                                        let selected = mode.id == current_id;
                                                        let mut resp = ui.selectable_label(selected, &mode.name);
                                                        if let Some(desc) = &mode.description {
                                                            resp = resp.on_hover_text(desc);
                                                        }
                                                        if resp.clicked() && !selected {
                                                            clicks.set_mode = Some(mode.id.clone());
                                                        }
                                                    }
                                                });
                                        });
                                    }
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                        if client.phase == Phase::Prompting {
                                            let stop_btn = egui::Button::new(
                                                egui::RichText::new(i18n.t("agent.stop"))
                                                    .color(ui.visuals().error_fg_color),
                                            )
                                            .corner_radius(6);
                                            clicks.stop = ui.add(stop_btn).clicked();
                                        } else {
                                            let can_send = client.phase == Phase::Ready && has_content;
                                            let send_btn = if can_send {
                                                egui::Button::new(
                                                    egui::RichText::new(i18n.t("agent.send"))
                                                        .strong()
                                                        .color(ui.visuals().strong_text_color()),
                                                )
                                                .fill(ui.visuals().selection.bg_fill)
                                                .corner_radius(6)
                                            } else {
                                                egui::Button::new(i18n.t("agent.send")).corner_radius(6)
                                            };
                                            clicks.send |= ui.add_enabled(can_send, send_btn).clicked();
                                        }
                                    });
                                });
                            });
                        });
                    if let Some(key) = note {
                        ui.colored_label(ui.visuals().warn_fg_color, i18n.t(key));
                    }
                    if let Some(picker) = picker {
                        draw_picker(ui, i18n, picker, &picker_items, indexing, &mut clicks);
                    }
                    ui.add_space(4.0);

                    ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                        agent_cards::draw_plan(ui, i18n, &client.transcript.plan);
                        let terminals = client.terminals().clone();
                        egui::ScrollArea::vertical()
                            .stick_to_bottom(true)
                            .auto_shrink(false)
                            .show(ui, |ui| {
                                for (i, entry) in client.transcript.entries.iter().enumerate() {
                                    ui.push_id(i, |ui| {
                                        if let Some(action) = draw_entry(ui, i18n, markdown, entry, &unsaved, &terminals) {
                                            clicks.card = Some(action);
                                        }
                                    });
                                    ui.add_space(6.0);
                                }
                                draw_phase(ui, i18n, &client.phase, &mut clicks);
                                if *show_log {
                                    ui.separator();
                                    let log = client.stderr_tail(LOG_LINES).join("\n");
                                    ui.add(
                                        egui::Label::new(egui::RichText::new(log).monospace().small())
                                            .wrap(),
                                    );
                                }
                            });
                    });
                });
            });

        let now = Instant::now();
        if clicks.close {
            self.toggle_agent_panel(&ctx);
        }
        if clicks.restart {
            self.start_agent(&ctx);
        }
        if clicks.new_session {
            self.new_agent_session(&ctx);
        }
        if clicks.open_settings {
            self.show_settings = true;
        }
        if clicks.open_folder {
            self.trigger_open_folder();
        }
        match clicks.card.take() {
            Some(CardAction::Open(path, line)) => self.open_agent_location(path, line),
            Some(CardAction::Permission { rpc_id, option_id }) => {
                if let Some(client) = &mut self.agent.client {
                    client.answer_permission(&rpc_id, &option_id);
                }
            }
            Some(CardAction::Diff(path)) => self.diff_agent_edit(&ctx, path),
            Some(CardAction::Save(path)) => self.save_agent_edit(&path),
            Some(CardAction::Revert(path)) => self.revert_agent_edit(&path),
            None => {}
        }
        if clicks.save_all {
            self.save_all_agent_edits();
        }
        if clicks.revert_all {
            self.revert_all_agent_edits();
        }
        if let Some(i) = clicks.remove_chip {
            self.agent.remove_chip(i);
        }
        if clicks.open_picker {
            self.agent.picker = Some(Picker { fresh: true, ..Picker::default() });
        }
        if clicks.close_picker || clicks.pick.is_some() {
            self.agent.picker = None;
            ctx.memory_mut(|m| m.request_focus(input_id()));
        }
        if let Some(path) = clicks.pick.take() {
            self.add_agent_chip(Chip::file(path));
        }
        if let Some(older) = clicks.history_step {
            self.agent.step_history(older);
        }
        if let Some(cmd) = clicks.insert_command {
            let name = cmd.trim_start_matches('/');
            self.agent.history_cursor = None;
            self.agent.input = format!("/{name} {}", self.agent.input.trim_start());
            ctx.memory_mut(|m| m.request_focus(input_id()));
        }
        if let Some(client) = &mut self.agent.client {
            if let Some(mode_id) = clicks.set_mode {
                client.set_mode(&mode_id, now);
            }
            if clicks.stop {
                client.cancel();
            }
            if let Some(method) = clicks.sign_in {
                client.authenticate(&method, now);
            }
            if clicks.send {
                let text = std::mem::take(&mut self.agent.input);
                if client.send_prompt_with(&self.agent.chips, text.trim(), now) {
                    self.agent.record_history(&text);
                    self.agent.chips.clear();
                    self.agent.note = None;
                } else {
                    self.agent.input = text;
                }
            }
        }
    }
}

impl TextEditorApp {
    /// The workspace's files for the `@` picker (empty while it is closed),
    /// and whether the index is still running.
    fn picker_items(&mut self, ctx: &egui::Context) -> (Vec<Item<PathBuf>>, bool) {
        if self.agent.picker.is_none() {
            return (Vec::new(), false);
        }
        let Some(explorer) = self.explorer.as_mut() else { return (Vec::new(), false) };
        let root = explorer.root().to_path_buf();
        let (files, done) = explorer.indexed_files(ctx);
        let items = files
            .iter()
            .map(|f| {
                let relative = f.path.strip_prefix(&root).unwrap_or(&f.path);
                let folder = relative.parent().map(|p| p.display().to_string()).unwrap_or_default();
                Item {
                    label: f.name.clone(),
                    detail: folder,
                    search: relative.display().to_string(),
                    payload: f.path.clone(),
                }
            })
            .collect();
        (items, !done)
    }

    fn add_agent_chip(&mut self, chip: Chip) {
        self.agent.add_chip(chip);
    }

    /// Add Selection to Agent: attaches the editor's selection (the caret's
    /// line when nothing is selected) and shows the panel.
    pub fn add_selection_to_agent(&mut self, ctx: &egui::Context) {
        let note = self.try_add_selection(ctx);
        self.agent.note = note;
        if !self.show_agent {
            self.toggle_agent_panel(ctx);
        } else {
            ctx.memory_mut(|m| m.request_focus(input_id()));
        }
    }

    /// `Some(key)` of the message to show when nothing was attached.
    fn try_add_selection(&mut self, ctx: &egui::Context) -> Option<&'static str> {
        let Some(path) = self.active_tab().current_path.clone() else {
            return Some("agent.context_unsaved");
        };
        let (a, b) = self.editor_selection(ctx)?;
        let text = &self.active_tab().text_content;
        let (start, end, selected) = if a == b {
            // Nothing selected: the caret's whole line.
            let line = crate::find::line_col(text, a).0;
            let row = text.split('\n').nth(line - 1).unwrap_or("");
            (line as u32, line as u32, row.to_owned())
        } else {
            let (start, end) = context::selection_lines(text, a, b);
            (start, end, text.chars().skip(a).take(b - a).collect())
        };
        if selected.len() > context::MAX_SELECTION_BYTES {
            return Some("agent.context_too_large");
        }
        self.add_agent_chip(Chip::selection(path, start, end, selected));
        None
    }
}

/// Removes a `@` the user just typed at the end of `input` (at the start or
/// after whitespace); `true` when there was one.
fn take_trailing_at(input: &mut String) -> bool {
    let Some(before) = input.strip_suffix('@') else { return false };
    if before.is_empty() || before.ends_with(char::is_whitespace) {
        input.pop();
        return true;
    }
    false
}

/// The `@` picker: a query field and the best matches. Up and Down move,
/// Enter picks, Escape closes.
fn draw_picker(
    ui: &mut egui::Ui,
    i18n: &I18n,
    picker: &mut Picker,
    items: &[Item<PathBuf>],
    indexing: bool,
    clicks: &mut Clicks,
) {
    let ranked = palette::rank(&picker.query, items);
    picker.selected = picker.selected.min(ranked.len().saturating_sub(1));
    let field_id = picker_id();
    if std::mem::take(&mut picker.fresh) {
        ui.memory_mut(|m| m.request_focus(field_id));
    }
    if ui.memory(|m| m.has_focus(field_id)) {
        let (up, down, enter, escape) = ui.input_mut(|i| {
            (
                i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp),
                i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown),
                i.consume_key(egui::Modifiers::NONE, egui::Key::Enter),
                i.consume_key(egui::Modifiers::NONE, egui::Key::Escape),
            )
        });
        if up {
            picker.selected = picker.selected.saturating_sub(1);
        }
        if down {
            picker.selected = (picker.selected + 1).min(ranked.len().saturating_sub(1));
        }
        if enter && let Some(&index) = ranked.get(picker.selected) {
            clicks.pick = Some(items[index].payload.clone());
        }
        if escape {
            clicks.close_picker = true;
        }
    }
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.label("@");
            ui.add(
                egui::TextEdit::singleline(&mut picker.query)
                    .id(field_id)
                    .hint_text(i18n.t("agent.pick_file"))
                    .desired_width(f32::INFINITY),
            );
        });
        for (row, &index) in ranked.iter().take(PICKER_ROWS).enumerate() {
            let item = &items[index];
            let text = if item.detail.is_empty() {
                item.label.clone()
            } else {
                format!("{}  {}", item.label, item.detail)
            };
            if ui.selectable_label(row == picker.selected, text).clicked() {
                clicks.pick = Some(item.payload.clone());
            }
        }
        if indexing {
            ui.label(egui::RichText::new(i18n.t("palette.indexing")).weak().small());
        } else if ranked.is_empty() {
            ui.label(egui::RichText::new(i18n.t("agent.no_files")).weak().small());
        }
    });
}

fn picker_id() -> egui::Id {
    egui::Id::unique("agent_file_picker")
}

fn input_id() -> egui::Id {
    egui::Id::unique("agent_prompt_input")
}

/// Whether the agent prompt or its `@` file picker holds keyboard focus.
pub(crate) fn input_has_focus(ctx: &egui::Context) -> bool {
    ctx.memory(|m| m.has_focus(input_id()) || m.has_focus(picker_id()))
}

fn draw_entry(
    ui: &mut egui::Ui,
    i18n: &I18n,
    markdown: &mut CommonMarkCache,
    entry: &Entry,
    unsaved: &[std::path::PathBuf],
    terminals: &Terminals,
) -> Option<CardAction> {
    match entry {
        Entry::User(text) => {
            egui::Frame::new()
                .fill(ui.visuals().faint_bg_color)
                .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
                .corner_radius(8)
                .inner_margin(egui::Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.add(egui::Label::new(text).selectable(true).wrap());
                });
        }
        Entry::Attached(chips) => {
            let mut action = None;
            ui.horizontal_wrapped(|ui| {
                for chip in chips {
                    if ui.small_button(&chip.label).on_hover_text(chip.path.display().to_string()).clicked() {
                        action = Some(CardAction::Open(chip.path.clone(), chip.line));
                    }
                }
            });
            return action;
        }
        Entry::AgentText(text) => {
            egui::Frame::new()
                .inner_margin(egui::Margin::symmetric(2, 2))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    CommonMarkViewer::new().show(ui, markdown, text);
                });
        }
        Entry::Thought(text) => {
            egui::Frame::new()
                .fill(ui.visuals().faint_bg_color.gamma_multiply(0.5))
                .corner_radius(6)
                .inner_margin(egui::Margin::symmetric(8, 6))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    egui::CollapsingHeader::new(egui::RichText::new(i18n.t("agent.thought")).weak())
                        .default_open(false)
                        .show(ui, |ui| {
                            ui.add(egui::Label::new(egui::RichText::new(text).weak()).wrap());
                        });
                });
        }
        Entry::Notice(Notice::Error(message)) => {
            egui::Frame::new()
                .fill(ui.visuals().error_fg_color.gamma_multiply(0.1))
                .stroke(egui::Stroke::new(1.0, ui.visuals().error_fg_color))
                .corner_radius(6)
                .inner_margin(egui::Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.colored_label(
                        ui.visuals().error_fg_color,
                        i18n.tf("agent.failed", &[("error", message)]),
                    );
                });
        }
        Entry::TurnEnd(reason) => {
            ui.horizontal(|ui| {
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new(i18n.tf("agent.turn_end", &[("reason", reason)]))
                        .weak()
                        .small(),
                );
            });
        }
        Entry::ToolCall(call) => return agent_cards::draw_tool_call(ui, i18n, markdown, call, unsaved, terminals),
        Entry::Permission(card) => return agent_cards::draw_permission(ui, i18n, card),
    }
    None
}

fn draw_phase(ui: &mut egui::Ui, i18n: &I18n, phase: &Phase, clicks: &mut Clicks) {
    match phase {
        Phase::Initializing | Phase::Authenticating | Phase::CreatingSession => {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(i18n.t("agent.starting"));
            });
        }
        Phase::Prompting => {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(egui::RichText::new(i18n.t("agent.working")).weak());
            });
        }
        Phase::NeedsAuth(choices) => {
            egui::Frame::new()
                .fill(ui.visuals().faint_bg_color)
                .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
                .corner_radius(6)
                .inner_margin(10)
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(i18n.t("agent.sign_in"));
                    ui.add_space(6.0);
                    for choice in choices {
                        let mut button = ui.button(&choice.name);
                        if let Some(description) = &choice.description {
                            button = button.on_hover_text(description);
                        }
                        if button.clicked() {
                            clicks.sign_in = Some(choice.id.clone());
                        }
                    }
                });
        }
        Phase::Ready => {}
        Phase::Failed(message) => {
            egui::Frame::new()
                .fill(ui.visuals().error_fg_color.gamma_multiply(0.1))
                .stroke(egui::Stroke::new(1.0, ui.visuals().error_fg_color))
                .corner_radius(6)
                .inner_margin(10)
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.colored_label(
                        ui.visuals().error_fg_color,
                        i18n.tf("agent.failed", &[("error", message)]),
                    );
                    ui.add_space(6.0);
                    clicks.restart |= ui.button(i18n.t("agent.restart")).clicked();
                });
        }
        Phase::Exited { code, stderr } => {
            let code = code.map_or_else(|| "?".to_owned(), |c| c.to_string());
            egui::Frame::new()
                .fill(ui.visuals().error_fg_color.gamma_multiply(0.1))
                .stroke(egui::Stroke::new(1.0, ui.visuals().error_fg_color))
                .corner_radius(6)
                .inner_margin(10)
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.colored_label(
                        ui.visuals().error_fg_color,
                        i18n.tf("agent.exited", &[("code", &code)]),
                    );
                    if !stderr.is_empty() {
                        ui.add_space(4.0);
                        ui.add(
                            egui::Label::new(egui::RichText::new(stderr.join("\n")).monospace().small())
                                .wrap(),
                        );
                    }
                    ui.add_space(6.0);
                    clicks.restart |= ui.button(i18n.t("agent.restart")).clicked();
                });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_typed_at_opens_the_picker_only_at_a_word_start() {
        let mut input = "look at @".to_owned();
        assert!(take_trailing_at(&mut input));
        assert_eq!(input, "look at ");
        let mut mail = "me@".to_owned();
        assert!(!take_trailing_at(&mut mail));
        assert_eq!(mail, "me@");
        let mut start = "@".to_owned();
        assert!(take_trailing_at(&mut start));
        assert!(start.is_empty());
    }

    #[test]
    fn test_chips_are_not_duplicated_and_can_be_removed() {
        let mut panel = AgentPanel::default();
        panel.add_chip(Chip::file("/w/a.rs".into()));
        panel.add_chip(Chip::file("/w/a.rs".into()));
        panel.add_chip(Chip::file("/w/b.rs".into()));
        assert_eq!(panel.chips.len(), 2);
        panel.remove_chip(9);
        panel.remove_chip(0);
        assert_eq!(panel.chips, vec![Chip::file("/w/b.rs".into())]);
    }

    fn folder(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("rred_agent_{name}_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The agent works in the workspace it was started in, so opening
    /// another folder stops it and starts it again there on the next frame.
    #[test]
    fn test_opening_another_folder_restarts_the_agent() {
        use crate::acp::fake_agent::{self, FakeOptions};
        let ctx = egui::Context::default();
        let (old, new) = (folder("old"), folder("new"));
        let mut app = TextEditorApp::default();
        app.open_folder(old.clone());
        app.agent.client =
            Some(Client::new(fake_agent::connect(FakeOptions::default()), None, old.clone(), Instant::now()));
        app.agent.chips.push(Chip::file(old.join("a.rs")));

        app.open_folder(old.clone());
        assert!(app.agent.client.is_some(), "the same folder again keeps the agent");

        app.open_folder(new.clone());
        assert!(app.agent.client.is_none(), "the old agent still runs");
        assert!(app.agent.chips.is_empty(), "chips of the old folder stay");

        // No command set, so the restart shows why it cannot start.
        app.poll_agent(&ctx);
        assert_eq!(app.agent.start_error, Some(StartError::NoCommand), "no restart was tried");
        app.agent.start_error = None;
        app.poll_agent(&ctx);
        assert_eq!(app.agent.start_error, None, "it restarts only once");
        let _ = std::fs::remove_dir_all(old);
        let _ = std::fs::remove_dir_all(new);
    }

    /// An agent that was never started stays stopped when a folder opens.
    #[test]
    fn test_opening_a_folder_does_not_start_an_idle_agent() {
        let ctx = egui::Context::default();
        let dir = folder("idle");
        let mut app = TextEditorApp::default();
        app.open_folder(dir.clone());
        app.poll_agent(&ctx);
        assert!(app.agent.client.is_none());
        assert_eq!(app.agent.start_error, None);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The ⚙ button in the panel header, next to Restart, opens Settings.
    #[test]
    fn test_the_header_gear_opens_settings() {
        use crate::app::test_support::*;
        let ctx = egui::Context::default();
        let mut app = TextEditorApp::default();
        assert!(app.i18n.select("en"));
        let mut shapes = Vec::new();
        for _ in 0..2 {
            shapes = run_frame_with_events(&ctx, Vec::new(), |ui| app.show_agent_panel(ui));
        }
        let (gear, _) = painted_text(&shapes, "⚙").expect("header lacks the gear");
        let (restart, _) = painted_text(&shapes, "⟲").expect("header lacks restart");
        assert!(gear.max.x <= restart.min.x, "the gear sits left of Restart");
        assert!((gear.center().y - restart.center().y).abs() < 1.0, "same row");

        run_frame_with_events(&ctx, click_events(gear.center()), |ui| app.show_agent_panel(ui));
        assert!(app.show_settings, "the gear did not open Settings");
    }

    #[test]
    fn test_editor_shortcuts_are_ignored_while_agent_input_has_focus() {
        use crate::app::test_support::*;
        let ctx = egui::Context::default();
        let mut app = TextEditorApp {
            show_welcome: false,
            show_agent: true,
            ..Default::default()
        };
        app.active_tab_mut().text_content = "line 1\nline 2\n".to_owned();
        run_frame_with_events(&ctx, Vec::new(), |ui| {
            ui.ctx().memory_mut(|m| m.request_focus(input_id()));
        });
        assert!(input_has_focus(&ctx));

        app.apply_shortcut(&ctx, crate::shortcuts::ShortcutAction::MoveLineDown);
        assert_eq!(app.active_tab().text_content, "line 1\nline 2\n");
    }

    #[test]
    fn test_prompt_history_steps_older_and_restores_draft() {
        let mut panel = AgentPanel::default();
        panel.record_history("first");
        panel.record_history("second");
        panel.record_history("second"); // consecutive duplicate ignored
        panel.input = "draft".to_owned();

        panel.step_history(true);
        assert_eq!(panel.input, "second");
        panel.step_history(true);
        assert_eq!(panel.input, "first");
        panel.step_history(true);
        assert_eq!(panel.input, "first");

        panel.step_history(false);
        assert_eq!(panel.input, "second");
        panel.step_history(false);
        assert_eq!(panel.input, "draft");
    }

    #[test]
    fn test_start_agent_without_workspace_does_not_fail_with_no_folder() {
        let ctx = egui::Context::default();
        let mut app = TextEditorApp::default();
        app.agent_settings.command = "missing_acp_binary_for_test".to_owned();
        app.start_agent(&ctx);
        assert_eq!(
            app.agent.start_error,
            Some(StartError::NotFound("missing_acp_binary_for_test".to_owned()))
        );
    }

    #[test]
    fn test_send_button_is_right_aligned_in_composer() {
        use crate::acp::fake_agent::{self, FakeOptions};
        use crate::app::test_support::*;
        let ctx = egui::Context::default();
        let mut app = TextEditorApp::default();
        assert!(app.i18n.select("en"));
        let root = folder("send_align");
        app.agent.client = Some(Client::new(
            fake_agent::connect(FakeOptions::default()),
            None,
            root.clone(),
            Instant::now(),
        ));
        let mut shapes = Vec::new();
        for _ in 0..2 {
            shapes = run_frame_with_events(&ctx, Vec::new(), |ui| app.show_agent_panel(ui));
        }
        let (at_btn, _) = painted_text(&shapes, "@").expect("composer lacks @ button");
        let (send_btn, _) = painted_text(&shapes, "Send").expect("composer lacks Send button");
        assert!(
            (at_btn.center().y - send_btn.center().y).abs() < 2.0,
            "@ and Send should be on the same row"
        );
        assert!(
            send_btn.min.x - at_btn.max.x > 150.0,
            "Send button should be right-aligned away from @"
        );
        let _ = std::fs::remove_dir_all(root);
    }
}
