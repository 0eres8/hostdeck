//! The file transfer tab: the folders of the remote computer, with drag and drop from this
//! computer, downloads, and the progress of what is being copied.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;

use eframe::egui::{self, Color32, Frame, Key, Margin, RichText, Sense, Stroke, Vec2};
use egui_phosphor::regular as icon;

use crate::model::{now_secs, Session};
use crate::screen::Phase;
use crate::sftp::{
    human_size, join_remote, parent_remote, Direction, Entry, Kind, Request, SftpSession, TransferState,
};
use crate::ui::theme::{self, session_color, Palette};

pub struct SftpView {
    pub session: SftpSession,
    /// Names selected in the folder that is shown.
    selected: BTreeSet<String>,
    /// The listing the selection belongs to, so it is dropped when the folder changes.
    listing: u64,
    /// Set while the path bar is being typed in.
    path_edit: Option<String>,
    /// The name being renamed and what it is becoming.
    rename: Option<(String, String)>,
    new_folder: Option<String>,
    /// Names waiting for the user to confirm that they go.
    confirm_delete: Vec<String>,
    /// An upload that would replace files, and the names it would replace.
    confirm_upload: Option<(Vec<PathBuf>, Vec<String>)>,
    show_log: bool,
}

impl SftpView {
    pub fn new(session: SftpSession) -> Self {
        Self {
            session,
            selected: BTreeSet::new(),
            listing: 0,
            path_edit: None,
            rename: None,
            new_folder: None,
            confirm_delete: Vec::new(),
            confirm_upload: None,
            show_log: false,
        }
    }

    pub fn phase(&self) -> Phase {
        self.session.shared().phase.clone()
    }

    pub fn is_running(&self) -> bool {
        self.session.is_running()
    }

    pub fn log_lines(&self) -> Vec<String> {
        self.session.shared().log.clone()
    }

    fn send(&self, request: Request) {
        self.session.send(request);
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, p: &Palette, session: &Session) {
        let (cwd, entries, busy, error, listing, connecting) = {
            let s = self.session.shared();
            (
                s.cwd.clone(),
                s.entries.clone(),
                s.busy.clone(),
                s.error.clone(),
                s.listing,
                s.phase == Phase::Connecting,
            )
        };
        // A new listing is a new folder: the old selection means nothing there.
        if listing != self.listing {
            self.listing = listing;
            self.selected.clear();
            self.rename = None;
        }

        self.toolbar(ui, p, &cwd, &entries, connecting);
        self.transfers_bar(ui, p);
        self.dialogs(ui, p, &cwd);

        let dropped = self.take_dropped_files(ui, &cwd, &entries);
        egui::CentralPanel::default().frame(Frame::new().fill(p.bg)).show(ui, |ui| {
            if let Some(message) = &error {
                banner(ui, p, message, &mut || self.session.shared().error = None);
            }
            if connecting {
                ui.add_space(60.0);
                ui.vertical_centered(|ui| {
                    ui.label(RichText::new(icon::FOLDERS).size(46.0).color(session_color(session.color)));
                    ui.label(RichText::new(format!("Opening the files of {}…", session.display_name())).color(p.muted));
                    ui.add_space(6.0);
                    ui.spinner();
                });
                ui.ctx().request_repaint_after(Duration::from_millis(250));
                return;
            }
            self.file_list(ui, p, &cwd, &entries, busy.is_some());
            if busy.is_some() {
                ui.ctx().request_repaint_after(Duration::from_millis(200));
            }
        });
        if dropped {
            ui.ctx().request_repaint();
        }
    }

    fn toolbar(&mut self, ui: &mut egui::Ui, p: &Palette, cwd: &str, entries: &[Entry], connecting: bool) {
        let mut go: Option<String> = None;
        let home = self.session.shared().home.clone();
        egui::Panel::top(egui::Id::new("sftp-bar"))
            .frame(Frame::new().fill(p.surface).inner_margin(Margin::symmetric(10, 6)).stroke(Stroke::new(1.0, p.border)))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.add_enabled_ui(!connecting, |ui| {
                        if ui.button(RichText::new(icon::ARROW_U_LEFT_UP).size(15.0)).on_hover_text("Up one folder").clicked() {
                            go = Some(parent_remote(cwd));
                        }
                        if ui.button(RichText::new(icon::ARROW_CLOCKWISE).size(15.0)).on_hover_text("Refresh").clicked() {
                            go = Some(cwd.to_string());
                        }
                        if ui.button(RichText::new(icon::HOUSE).size(15.0)).on_hover_text("Home folder").clicked() {
                            go = Some(home.clone());
                        }
                        // The buttons are laid out from the right, so the path field can
                        // take exactly the space that is left over.
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button(format!("{}  Upload…", icon::FILE_ARROW_UP)).on_hover_text("Pick files to copy to this folder").clicked()
                                && let Some(files) = rfd::FileDialog::new().pick_files()
                            {
                                self.start_upload(files, entries);
                            }
                            if ui
                                .add_enabled(!self.selected.is_empty(), egui::Button::new(format!("{}  Download", icon::FILE_ARROW_DOWN)))
                                .on_hover_text("Copy what is selected to this computer")
                                .clicked()
                            {
                                self.send(Request::Download(self.selected_paths(cwd)));
                            }
                            if ui.button(RichText::new(icon::FOLDER_PLUS).size(15.0)).on_hover_text("New folder").clicked() {
                                self.new_folder = Some(String::new());
                            }
                            ui.add_space(2.0);
                            // The path turns into a text field as soon as it is clicked, so
                            // a folder can be typed or pasted straight in.
                            let width = ui.available_width().max(120.0);
                            let mut editing = self.path_edit.take();
                            match &mut editing {
                                Some(text) => {
                                    let field = ui.add(
                                        egui::TextEdit::singleline(text).desired_width(width).margin(Margin::symmetric(8, 4)),
                                    );
                                    // Ask about Enter before taking focus back: requesting
                                    // focus in the same frame would hide that the field
                                    // just lost it.
                                    if field.lost_focus() {
                                        if ui.input(|i| i.key_pressed(Key::Enter)) {
                                            go = Some(text.clone());
                                        }
                                        editing = None;
                                    } else {
                                        field.request_focus();
                                    }
                                }
                                None => {
                                    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 26.0), Sense::click());
                                    ui.painter().rect_filled(rect, 6.0, p.bg);
                                    ui.painter().rect_stroke(rect, 6.0, Stroke::new(1.0, p.border), egui::StrokeKind::Inside);
                                    ui.painter_at(rect.shrink2(Vec2::new(8.0, 0.0))).text(
                                        rect.left_center() + Vec2::new(8.0, 0.0),
                                        egui::Align2::LEFT_CENTER,
                                        cwd,
                                        egui::FontId::proportional(13.5),
                                        p.text,
                                    );
                                    if resp.on_hover_text("Click to type a folder").clicked() {
                                        editing = Some(cwd.to_string());
                                    }
                                }
                            }
                            self.path_edit = editing;
                        });
                    });
                });
            });
        if let Some(path) = go {
            self.send(Request::List(path));
        }
    }

    /// The status line under the file list: what is happening, what is being copied, and
    /// the connection log when it is asked for.
    fn transfers_bar(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let (transfers, download_dir, busy, log) = {
            let s = self.session.shared();
            (s.transfers.clone(), s.download_dir.clone(), s.busy.clone(), if self.show_log { s.log.clone() } else { Vec::new() })
        };
        let running = transfers.iter().filter(|t| t.state == TransferState::Running).count();
        let mut clear = false;
        let mut cancel = false;
        let mut show_log = self.show_log;
        egui::Panel::bottom("sftp-transfers")
            .frame(Frame::new().fill(p.surface).inner_margin(Margin::symmetric(12, 6)).stroke(Stroke::new(1.0, p.border)))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let done = transfers.len() - running;
                    match (&busy, running) {
                        (Some(what), _) => {
                            ui.spinner();
                            ui.label(RichText::new(format!("{what}…")).size(12.5).color(p.muted));
                        }
                        (None, 0) => {
                            ui.label(RichText::new(format!("{}  Connected", icon::CHECK)).size(12.5).color(p.success));
                        }
                        (None, _) => {}
                    }
                    if !transfers.is_empty() {
                        let text = if running > 0 { format!("{running} running · {done} finished") } else { format!("{done} finished") };
                        ui.label(RichText::new(format!("{}  {text}", icon::ARROWS_DOWN_UP)).size(12.0).color(p.muted));
                    }
                    if !download_dir.is_empty() {
                        ui.label(RichText::new(format!("· downloads go to {download_dir}")).size(12.0).color(p.muted));
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.selectable_label(show_log, "Log").on_hover_text("What the ssh client reported").clicked() {
                            show_log = !show_log;
                        }
                        if ui.add_enabled(done > 0, egui::Button::new("Clear finished").small()).clicked() {
                            clear = true;
                        }
                        if ui.add_enabled(running > 0, egui::Button::new(format!("{}  Stop", icon::X)).small()).clicked() {
                            cancel = true;
                        }
                    });
                });
                if !log.is_empty() {
                    egui::ScrollArea::vertical().id_salt("sftp-log").max_height(120.0).stick_to_bottom(true).show(ui, |ui| {
                        for line in log.iter().rev().take(200).rev() {
                            ui.label(RichText::new(line).monospace().size(11.5).color(p.muted));
                        }
                    });
                }
                egui::ScrollArea::vertical().id_salt("sftp-transfer-list").max_height(120.0).stick_to_bottom(true).show(ui, |ui| {
                    for t in transfers.iter().rev().take(40).rev() {
                        ui.horizontal(|ui| {
                            let arrow = if t.direction == Direction::Upload { icon::ARROW_FAT_LINE_UP } else { icon::ARROW_FAT_LINE_DOWN };
                            ui.label(RichText::new(arrow).size(13.0).color(p.muted));
                            ui.label(RichText::new(&t.name).size(12.5));
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                match &t.state {
                                    TransferState::Running => {
                                        let fraction = if t.total > 0 { t.done as f32 / t.total as f32 } else { 0.0 };
                                        ui.add(
                                            egui::ProgressBar::new(fraction.clamp(0.0, 1.0))
                                                .desired_width(160.0)
                                                .text(RichText::new(format!("{} / {}", human_size(t.done), human_size(t.total))).size(11.0)),
                                        );
                                    }
                                    TransferState::Done => {
                                        ui.label(RichText::new(format!("{}  {}", icon::CHECK, human_size(t.done))).size(12.0).color(p.success));
                                    }
                                    TransferState::Cancelled => {
                                        ui.label(RichText::new(format!("{}  Stopped", icon::PROHIBIT)).size(12.0).color(p.muted));
                                    }
                                    TransferState::Failed(why) => {
                                        ui.label(RichText::new(format!("{}  Failed", icon::WARNING_CIRCLE)).size(12.0).color(p.danger))
                                            .on_hover_text(why);
                                    }
                                }
                            });
                        });
                    }
                });
            });
        self.show_log = show_log;
        if cancel {
            self.session.cancel();
        }
        if clear {
            self.session.shared().transfers.retain(|t| t.state == TransferState::Running);
        }
        if running > 0 {
            ui.ctx().request_repaint_after(Duration::from_millis(100));
        }
    }

    fn file_list(&mut self, ui: &mut egui::Ui, p: &Palette, cwd: &str, entries: &[Entry], busy: bool) {
        let mut open: Option<String> = None;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.add_space(4.0);
            if entries.is_empty() {
                ui.add_space(40.0);
                ui.vertical_centered(|ui| {
                    ui.label(RichText::new(icon::FOLDER_OPEN).size(34.0).color(p.muted));
                    ui.label(RichText::new("This folder is empty").color(p.muted));
                    ui.label(RichText::new("Drag files here from your computer to upload them.").size(12.0).color(p.muted));
                });
                return;
            }
            for entry in entries {
                let selected = self.selected.contains(&entry.name);
                let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 26.0), Sense::click());
                let fill = if selected {
                    p.selected
                } else if resp.hovered() {
                    p.hover
                } else {
                    Color32::TRANSPARENT
                };
                ui.painter().rect_filled(rect, 6.0, fill);
                let (glyph, color) = match entry.kind {
                    Kind::Dir => (icon::FOLDER, p.accent),
                    Kind::Link => (icon::ARROW_BEND_UP_RIGHT, p.muted),
                    Kind::File => (icon::FILE, p.muted),
                };
                let painter = ui.painter_at(rect);
                painter.text(rect.left_center() + Vec2::new(10.0, 0.0), egui::Align2::LEFT_CENTER, glyph, egui::FontId::proportional(15.0), color);
                let right = rect.right() - 10.0;
                painter.text(
                    egui::Pos2::new(right, rect.center().y),
                    egui::Align2::RIGHT_CENTER,
                    permissions(entry),
                    egui::FontId::monospace(11.5),
                    p.muted,
                );
                painter.text(
                    egui::Pos2::new(right - 90.0, rect.center().y),
                    egui::Align2::RIGHT_CENTER,
                    entry.modified.map(ago).unwrap_or_default(),
                    egui::FontId::proportional(12.0),
                    p.muted,
                );
                painter.text(
                    egui::Pos2::new(right - 200.0, rect.center().y),
                    egui::Align2::RIGHT_CENTER,
                    if entry.is_dir() { String::new() } else { human_size(entry.size) },
                    egui::FontId::proportional(12.0),
                    p.muted,
                );
                // The name is painted last and clipped, so it never runs into the columns.
                let name_rect = egui::Rect::from_min_max(
                    egui::Pos2::new(rect.left() + 32.0, rect.top()),
                    egui::Pos2::new(right - 270.0, rect.bottom()),
                );
                ui.painter_at(name_rect).text(
                    name_rect.left_center(),
                    egui::Align2::LEFT_CENTER,
                    &entry.name,
                    egui::FontId::proportional(14.0),
                    p.text,
                );

                let resp = resp.on_hover_text(join_remote(cwd, &entry.name));
                if resp.clicked() {
                    let ctrl = ui.input(|i| i.modifiers.ctrl || i.modifiers.command);
                    if !ctrl {
                        self.selected.clear();
                    }
                    if !self.selected.insert(entry.name.clone()) && ctrl {
                        self.selected.remove(&entry.name);
                    }
                }
                if resp.double_clicked() {
                    open = Some(join_remote(cwd, &entry.name));
                }
                // A right-click on something that is not selected selects it first, so
                // the menu always acts on what was clicked.
                if resp.secondary_clicked() && !self.selected.contains(&entry.name) {
                    self.selected.clear();
                    self.selected.insert(entry.name.clone());
                }
                resp.context_menu(|ui| {
                    if ui.button(format!("{}  Download", icon::FILE_ARROW_DOWN)).clicked() {
                        self.send(Request::Download(self.selected_paths(cwd)));
                        ui.close();
                    }
                    if ui.add_enabled(self.selected.len() == 1, egui::Button::new(format!("{}  Rename…", icon::PENCIL_SIMPLE))).clicked() {
                        self.rename = Some((entry.name.clone(), entry.name.clone()));
                        ui.close();
                    }
                    if ui.button(format!("{}  Copy path", icon::COPY)).clicked() {
                        ui.ctx().copy_text(join_remote(cwd, &entry.name));
                        ui.close();
                    }
                    ui.separator();
                    if ui.button(RichText::new(format!("{}  Delete…", icon::TRASH)).color(p.danger)).clicked() {
                        self.confirm_delete = self.selected.iter().cloned().collect();
                        ui.close();
                    }
                });
            }
            ui.add_space(8.0);
            ui.label(
                RichText::new(format!(
                    "{} item{} · double-click a folder to open it, a file to download it",
                    entries.len(),
                    if entries.len() == 1 { "" } else { "s" }
                ))
                .size(11.5)
                .color(p.muted),
            );
        });
        if let Some(path) = open
            && !busy
        {
            self.send(Request::Open(path));
        }
        // Delete also works from the keyboard while the file list is under the pointer.
        if !self.selected.is_empty() && ui.ui_contains_pointer() && ui.input(|i| i.key_pressed(Key::Delete)) {
            self.confirm_delete = self.selected.iter().cloned().collect();
        }
    }

    /// Files dropped on the tab from the desktop are uploaded into the folder that is open.
    fn take_dropped_files(&mut self, ui: &mut egui::Ui, cwd: &str, entries: &[Entry]) -> bool {
        let (hovering, dropped) = ui.ctx().input(|i| {
            (
                !i.raw.hovered_files.is_empty(),
                i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).collect::<Vec<PathBuf>>(),
            )
        });
        if hovering {
            let p = self.session.shared().phase.clone();
            if p == Phase::Connected {
                let area = ui.available_rect_before_wrap();
                let painter = ui.ctx().layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::new("sftp-drop")));
                painter.rect_filled(area, 0.0, Color32::from_black_alpha(150));
                painter.rect_stroke(area.shrink(8.0), 12.0, Stroke::new(2.0, Color32::WHITE), egui::StrokeKind::Inside);
                painter.text(
                    area.center(),
                    egui::Align2::CENTER_CENTER,
                    format!("{}  Drop to upload to {cwd}", icon::FILE_ARROW_UP),
                    egui::FontId::proportional(20.0),
                    Color32::WHITE,
                );
            }
        }
        if dropped.is_empty() || self.phase() != Phase::Connected {
            return false;
        }
        self.start_upload(dropped, entries);
        true
    }

    fn dialogs(&mut self, ui: &mut egui::Ui, p: &Palette, cwd: &str) {
        let ctx = ui.ctx().clone();
        if let Some(mut name) = self.new_folder.take() {
            let mut done = false;
            let mut cancel = false;
            let resp = egui::Modal::new(egui::Id::new("sftp-new-folder")).show(&ctx, |ui| {
                ui.set_width(380.0);
                ui.label(RichText::new(format!("{}  New folder", icon::FOLDER_PLUS)).font(theme::semibold(16.0)));
                ui.add_space(8.0);
                let field = ui.add(egui::TextEdit::singleline(&mut name).hint_text("Folder name").desired_width(f32::INFINITY));
                if field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                    done = true;
                }
                field.request_focus();
                ui.add_space(8.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.add(egui::Button::new(RichText::new("Create").color(Color32::WHITE)).fill(p.accent)).clicked() {
                        done = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });
            let clean = name.trim().trim_matches('/').to_string();
            if done && !clean.is_empty() {
                self.send(Request::MakeDir(join_remote(cwd, &clean)));
            } else if !(cancel || resp.should_close()) {
                self.new_folder = Some(name);
            }
        }

        if let Some((from, mut to)) = self.rename.take() {
            let mut done = false;
            let mut cancel = false;
            let resp = egui::Modal::new(egui::Id::new("sftp-rename")).show(&ctx, |ui| {
                ui.set_width(380.0);
                ui.label(RichText::new(format!("{}  Rename “{from}”", icon::PENCIL_SIMPLE)).font(theme::semibold(16.0)));
                ui.add_space(8.0);
                let field = ui.add(egui::TextEdit::singleline(&mut to).desired_width(f32::INFINITY));
                if field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                    done = true;
                }
                field.request_focus();
                ui.add_space(8.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.add(egui::Button::new(RichText::new("Rename").color(Color32::WHITE)).fill(p.accent)).clicked() {
                        done = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });
            let clean = to.trim().trim_matches('/').to_string();
            if done && !clean.is_empty() && clean != from {
                self.send(Request::Rename(join_remote(cwd, &from), join_remote(cwd, &clean)));
            } else if !(done || cancel || resp.should_close()) {
                self.rename = Some((from, to));
            }
        }

        if let Some((paths, replaced)) = self.confirm_upload.take() {
            let mut yes = false;
            let mut no = false;
            let resp = egui::Modal::new(egui::Id::new("sftp-replace")).show(&ctx, |ui| {
                ui.set_width(420.0);
                ui.label(RichText::new(format!("{}  Replace on the server?", icon::WARNING_CIRCLE)).font(theme::semibold(16.0)));
                ui.add_space(6.0);
                let what = if replaced.len() == 1 {
                    format!("“{}” is already in {cwd} and would be overwritten.", replaced[0])
                } else {
                    format!("{} of these items are already in {cwd} and would be overwritten.", replaced.len())
                };
                ui.label(what);
                ui.label(RichText::new(replaced.join(", ")).size(12.0).color(p.muted));
                ui.add_space(10.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.add(egui::Button::new(RichText::new("Replace").color(Color32::WHITE)).fill(p.danger)).clicked() {
                        yes = true;
                    }
                    if ui.button("Cancel").clicked() {
                        no = true;
                    }
                });
            });
            if yes {
                self.send(Request::Upload(paths));
            } else if !(no || resp.should_close()) {
                self.confirm_upload = Some((paths, replaced));
            }
        }

        if !self.confirm_delete.is_empty() {
            let names = std::mem::take(&mut self.confirm_delete);
            let mut yes = false;
            let mut no = false;
            let resp = egui::Modal::new(egui::Id::new("sftp-delete")).show(&ctx, |ui| {
                ui.set_width(400.0);
                ui.label(RichText::new(format!("{}  Delete on the server?", icon::WARNING_CIRCLE)).font(theme::semibold(16.0)));
                ui.add_space(6.0);
                let what = if names.len() == 1 {
                    format!("“{}” is removed from {cwd}.", names[0])
                } else {
                    format!("{} items are removed from {cwd}.", names.len())
                };
                ui.label(what);
                ui.label(RichText::new("Folders are deleted with everything in them. This cannot be undone.").size(12.0).color(p.muted));
                ui.add_space(10.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.add(egui::Button::new(RichText::new("Delete").color(Color32::WHITE)).fill(p.danger)).clicked() {
                        yes = true;
                    }
                    if ui.button("Cancel").clicked() {
                        no = true;
                    }
                });
            });
            if yes {
                self.send(Request::Remove(names.iter().map(|n| join_remote(cwd, n)).collect()));
                self.selected.clear();
            } else if !(no || resp.should_close()) {
                self.confirm_delete = names;
            }
        }
    }

    fn selected_paths(&self, cwd: &str) -> Vec<String> {
        self.selected.iter().map(|name| join_remote(cwd, name)).collect()
    }

    /// Upload, but ask first when something in the folder would be replaced.
    fn start_upload(&mut self, paths: Vec<PathBuf>, entries: &[Entry]) {
        if paths.is_empty() {
            return;
        }
        let replaced: Vec<String> = paths
            .iter()
            .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
            .filter(|name| entries.iter().any(|e| &e.name == name))
            .collect();
        match replaced.is_empty() {
            true => self.send(Request::Upload(paths)),
            false => self.confirm_upload = Some((paths, replaced)),
        }
    }
}

fn banner(ui: &mut egui::Ui, p: &Palette, message: &str, dismiss: &mut dyn FnMut()) {
    Frame::new()
        .fill(p.danger.gamma_multiply(0.15))
        .stroke(Stroke::new(1.0, p.danger.gamma_multiply(0.6)))
        .corner_radius(8)
        .inner_margin(Margin::symmetric(12, 7))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(icon::WARNING_CIRCLE).color(p.danger));
                ui.label(RichText::new(message).size(12.5));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button(icon::X).on_hover_text("Dismiss").clicked() {
                        dismiss();
                    }
                });
            });
        });
    ui.add_space(4.0);
}

/// `drwxr-xr-x` from the mode bits the server sent.
fn permissions(entry: &Entry) -> String {
    let Some(mode) = entry.permissions else { return String::new() };
    let kind = match entry.kind {
        Kind::Dir => 'd',
        Kind::Link => 'l',
        Kind::File => '-',
    };
    let bit = |shift: u32, c: char| if mode & (1 << shift) != 0 { c } else { '-' };
    let mut out = String::with_capacity(10);
    out.push(kind);
    for group in [6, 3, 0] {
        out.push(bit(group + 2, 'r'));
        out.push(bit(group + 1, 'w'));
        out.push(bit(group, 'x'));
    }
    out
}

/// How long ago a file was changed, in the same words as the home screen.
fn ago(secs: u64) -> String {
    let now = now_secs();
    if secs > now + 60 {
        return "in the future".into();
    }
    match now.saturating_sub(secs) {
        0..=59 => "just now".into(),
        d @ 60..=3599 => format!("{} min ago", d / 60),
        d @ 3600..=86_399 => format!("{} h ago", d / 3600),
        d @ 86_400..=2_591_999 => format!("{} days ago", d / 86_400),
        d => format!("{} months ago", d / 2_592_000),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(kind: Kind, permissions: Option<u32>) -> Entry {
        Entry { name: "x".into(), kind, size: 0, modified: None, permissions }
    }

    #[test]
    fn permissions_read_like_ls() {
        assert_eq!(permissions(&entry(Kind::File, Some(0o644))), "-rw-r--r--");
        assert_eq!(permissions(&entry(Kind::Dir, Some(0o755))), "drwxr-xr-x");
        assert_eq!(permissions(&entry(Kind::Link, Some(0o777))), "lrwxrwxrwx");
        assert_eq!(permissions(&entry(Kind::File, None)), "");
    }

    #[test]
    fn modification_times_are_in_plain_words() {
        let now = now_secs();
        assert_eq!(ago(now), "just now");
        assert_eq!(ago(now - 120), "2 min ago");
        assert_eq!(ago(now - 7200), "2 h ago");
        assert_eq!(ago(now - 3 * 86_400), "3 days ago");
        assert_eq!(ago(now - 90 * 86_400), "3 months ago");
        // A clock skew on the server must not wrap around.
        assert_eq!(ago(now + 1_000), "in the future");
    }
}
