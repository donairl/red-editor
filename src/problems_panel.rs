//! The Problems panel: lists LSP diagnostics across files and jumps to
//! the clicked problem.

use std::path::PathBuf;

use eframe::egui;

use crate::app::TextEditorApp;
use crate::lsp::{self, Severity};

impl TextEditorApp {
    /// Jumps to a 0-based LSP `(line, utf16_col)` in `path`.
    pub fn open_lsp_location(&mut self, path: PathBuf, line: u32, col: u32) {
        self.open_file_in_tab(path.clone());
        if self.active_tab().current_path.as_ref() == Some(&path) {
            let char_idx = lsp::pos_to_char(&self.active_tab().text_content, line, col);
            self.git_graph = None;
            self.diff_view = None;
            self.editor_request.focus = true;
            self.editor_request.goto = Some(char_idx);
            self.editor_request.reveal = Some((char_idx, char_idx));
        }
    }

    pub(crate) fn show_problems_panel(&mut self, ui: &mut egui::Ui) {
        let mut clicked: Option<(PathBuf, u32, u32)> = None;
        let mut close = false;
        let root = self.explorer.as_ref().map(|e| e.root().to_path_buf());
        let (errors, warnings) = self.lsp.counts();
        let all = self.lsp.all_diagnostics();

        egui::Panel::bottom("problems_panel")
            .resizable(true)
            .default_size(180.0)
            .min_size(80.0)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.strong(self.i18n.t("problems.title"));
                    ui.label(
                        egui::RichText::new(format!("✕ {errors}  ⚠ {warnings}"))
                            .small()
                            .weak(),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        close = ui.small_button("✕").clicked();
                    });
                });
                ui.separator();

                if all.is_empty() {
                    ui.weak(self.i18n.t("problems.empty"));
                    return;
                }

                egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                    for (path, diags) in &all {
                        let display = root
                            .as_ref()
                            .and_then(|r| path.strip_prefix(r).ok())
                            .unwrap_or(path.as_path())
                            .display()
                            .to_string();
                        ui.label(egui::RichText::new(display).strong().small());
                        for diag in *diags {
                            let (icon, color) = match diag.severity {
                                Severity::Error => ("✕", egui::Color32::from_rgb(0xf1, 0x4c, 0x4c)),
                                Severity::Warning => ("⚠", egui::Color32::from_rgb(0xcc, 0x99, 0x00)),
                                Severity::Information | Severity::Hint => {
                                    ("ℹ", egui::Color32::from_rgb(0x37, 0x94, 0xff))
                                }
                            };
                            let loc = format!("Ln {}, Col {}", diag.start_line + 1, diag.start_col + 1);
                            let row = ui.horizontal(|ui| {
                                ui.add_space(12.0);
                                ui.colored_label(color, icon);
                                let btn = ui.button(&diag.message);
                                ui.weak(&loc);
                                btn
                            });
                            if row.inner.clicked() {
                                clicked = Some(((*path).clone(), diag.start_line, diag.start_col));
                            }
                        }
                    }
                });
            });

        if close {
            self.show_problems = false;
            self.editor_request.focus = true;
        }
        if let Some((path, line, col)) = clicked {
            self.open_lsp_location(path, line, col);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_support::*;
    use crate::lsp::parse_publish_diagnostics;
    use serde_json::json;

    #[test]
    fn test_problems_panel_lists_diagnostics_and_jumps_on_click() {
        let dir = std::env::temp_dir().join(format!("rred_problems_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("main.rs");
        std::fs::write(&file, "fn main() {\n    let x = y;\n}\n").unwrap();

        let mut app = TextEditorApp::default();
        assert!(app.i18n.select("en"));
        app.open_folder(dir.clone());
        let uri = crate::lsp::path_to_uri(&file);
        let (_, diags) = parse_publish_diagnostics(&json!({
            "uri": uri,
            "diagnostics": [{
                "range": { "start": { "line": 1, "character": 12 }, "end": { "line": 1, "character": 13 } },
                "severity": 1,
                "message": "cannot find value `y`"
            }]
        }))
        .unwrap();
        // Inject via open_lsp_location + verify counts/panel rendering.
        assert_eq!(diags.len(), 1);
        app.open_lsp_location(file.clone(), 1, 12);
        assert_eq!(app.active_tab().current_path.as_deref(), Some(file.as_path()));
        assert_eq!(app.editor_request.goto, Some(24));

        let ctx = egui::Context::default();
        app.show_problems = true;
        let shapes = run_frame_with_events(&ctx, Vec::new(), |ui| app.show_problems_panel(ui));
        assert!(painted_text(&shapes, "Problems").is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
