//! The drawer at the bottom of the editor, with the assistant (see [`crate::agent`]) and the
//! slide's caption. Closed, it shows nothing at all: a drag up from the canvas's bottom edge opens
//! it, and a drag back down closes it. The rail's Terminal button and Cmd+J do both.

use crate::agent::{chat_models, Line, Model};
use crate::ai::BackendKind;
use crate::app::{Action, BioCartoon};
use crate::theme;
use egui::{CursorIcon, Key, Margin, Modifiers, Pos2, Rect, RichText, Sense, Stroke, Vec2};
use egui_phosphor::regular as ph;

const DEFAULT_H: f32 = 240.0;
/// The least height it stays open at; let go below [`CLOSE_H`] and it closes.
const MIN_H: f32 = 140.0;
const CLOSE_H: f32 = 80.0;

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum DrawerTab {
    #[default]
    Agent,
    Caption,
}

pub struct Drawer {
    /// 0 when closed.
    height: f32,
    /// The height it opens to with Cmd+J.
    last_height: f32,
    /// It is being dragged.
    dragging: bool,
    pub tab: DrawerTab,
    /// Put the cursor in the tab's text box on the next frame.
    focus: bool,
    /// The caption is being typed: its undo step has been taken.
    typing_caption: bool,
}

impl Default for Drawer {
    fn default() -> Self {
        Self { height: 0.0, last_height: DEFAULT_H, dragging: false, tab: DrawerTab::Agent, focus: false, typing_caption: false }
    }
}

impl Drawer {
    pub fn open(&mut self, tab: DrawerTab) {
        self.tab = tab;
        self.height = self.last_height;
        self.focus = true;
    }

    pub fn is_open(&self) -> bool {
        self.height > 0.0
    }

    pub fn toggle(&mut self) {
        if self.height > 0.0 {
            self.height = 0.0;
        } else {
            self.open(self.tab);
        }
    }

    /// Where a drag that ended at `height` leaves it.
    fn settle(&mut self, height: f32) {
        self.height = if height < CLOSE_H { 0.0 } else { height.max(MIN_H) };
        if self.height > 0.0 {
            self.last_height = self.height;
        }
    }
}

impl BioCartoon {
    /// Cmd+J, also while typing in the drawer.
    pub(crate) fn drawer_key(&mut self, ctx: &egui::Context) {
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::J)) {
            self.drawer.toggle();
        }
    }

    /// Call after the side panels and before the canvas, whose bottom part it takes.
    pub(crate) fn drawer_ui(&mut self, ui: &mut egui::Ui) {
        let area = ui.available_rect_before_wrap();
        let max = area.height() * 0.75;
        self.drawer.height = self.drawer.height.min(max);
        if self.drawer.height > 0.0 {
            let frame = egui::Frame::new().fill(theme::panel()).inner_margin(Margin { left: 14, right: 14, top: 10, bottom: 8 });
            egui::Panel::bottom("drawer").exact_size(self.drawer.height).resizable(false).frame(frame).show_separator_line(false).show(ui, |ui| {
                // Whatever doesn't fit while it is dragged open or shut is cut off, not spilled.
                ui.set_clip_rect(ui.clip_rect().intersect(Rect::from_min_size(Pos2::new(area.left(), area.bottom() - self.drawer.height), Vec2::new(area.width(), self.drawer.height))));
                self.drawer_contents(ui);
            });
        } else {
            self.drawer.typing_caption = false;
        }

        // The strip to drag it by, the same one open and closed so a drag carries on through both.
        // In its own layer, as the canvas takes every press over it, but below the dialogs.
        let touch = ui.input(|i| i.has_touch_screen());
        let grab = if touch { 18.0 } else { 8.0 };
        let top = area.bottom() - self.drawer.height;
        let strip = Rect::from_min_size(Pos2::new(area.left(), top - grab), Vec2::new(area.width(), grab + if self.drawer.height > 0.0 { 4.0 } else { 0.0 }));
        let ctx = ui.ctx().clone();
        // Drawn with the panels, so under any dialog.
        let edge = ui.painter().clone();
        egui::Area::new(egui::Id::new("drawer_strip")).fixed_pos(strip.min).constrain(false).order(egui::Order::Middle).show(&ctx, |ui| {
            let (_, _) = ui.allocate_exact_size(strip.size(), Sense::hover());
            let r = ui.interact(strip, egui::Id::new("drawer_drag"), Sense::drag());
            if r.hovered() || r.dragged() {
                ctx.set_cursor_icon(CursorIcon::ResizeVertical);
            }
            if self.drawer.height > 0.0 {
                let line = if r.hovered() || r.dragged() { theme::accent() } else { theme::border() };
                edge.hline(area.x_range(), top, Stroke::new(1.0, line));
            }
            // The press's origin and position can be gone by the frame it ends in, so a drag is
            // followed while it lasts. A press that never moves changes nothing.
            if r.dragged() {
                if let Some((from, to)) = ui.input(|i| i.pointer.press_origin().zip(i.pointer.latest_pos())) {
                    self.drawer.dragging |= (from.y - to.y).abs() > 6.0;
                    if self.drawer.dragging {
                        self.drawer.height = (area.bottom() - to.y).clamp(0.0, max);
                    }
                }
            } else if std::mem::take(&mut self.drawer.dragging) {
                self.drawer.settle(self.drawer.height);
                // Not on a touch screen, where it would bring up the keyboard.
                self.drawer.focus = self.drawer.height > 0.0 && !touch;
                ctx.request_repaint();
            }
        });
    }

    fn drawer_contents(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            for (tab, icon, label) in [(DrawerTab::Agent, ph::TERMINAL_WINDOW, "Agent"), (DrawerTab::Caption, ph::TEXT_ALIGN_LEFT, "Caption")] {
                if ui.add(egui::Button::new(format!("{icon}  {label}")).selected(self.drawer.tab == tab)).clicked() {
                    self.drawer.tab = tab;
                    self.drawer.focus = true;
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.add(egui::Button::new(ph::X).frame(false)).on_hover_text("Close (Cmd+J)").clicked() {
                    self.drawer.height = 0.0;
                }
                match self.drawer.tab {
                    DrawerTab::Agent => {
                        if !self.agent.log.is_empty() && ui.button("Clear").on_hover_text("Start a new conversation").clicked() {
                            self.agent.clear();
                        }
                        let model = self.agent_model();
                        let label = if model.ready() { model.label() } else { "Choose a model".into() };
                        if ui.add_enabled(!self.agent.busy(), egui::Button::new(format!("{label}  {}", ph::CARET_DOWN)).truncate()).on_hover_text("Claude, Gemini, GPT or your own vLLM server").clicked() {
                            self.open_agent_setup(false);
                        }
                    }
                    DrawerTab::Caption => {
                        if !self.slide().caption.is_empty() && ui.button(format!("{}  Copy", ph::COPY)).clicked() {
                            ui.ctx().copy_text(self.slide().caption.clone());
                            self.toast("Caption copied");
                        }
                    }
                }
            });
        });
        ui.add_space(6.0);
        match self.drawer.tab {
            DrawerTab::Agent => self.agent_tab(ui),
            DrawerTab::Caption => self.caption_tab(ui),
        }
    }

    fn agent_tab(&mut self, ui: &mut egui::Ui) {
        let row = ui.spacing().interact_size.y + 8.0;
        let mono = |t: String| RichText::new(t).monospace();
        egui::ScrollArea::vertical().id_salt("agent_log").auto_shrink([false, false]).stick_to_bottom(true).max_height((ui.available_height() - row).max(0.0)).show(ui, |ui| {
            if self.agent.log.is_empty() {
                let hint = if self.agent_model().ready() {
                    "Ask for pictures or a whole figure, such as \"add a macrophage engulfing a bacterium, with labels\"."
                } else {
                    "Ask for pictures or a whole figure. The first message asks you to connect Claude, Gemini, GPT or your own vLLM server."
                };
                ui.label(RichText::new(hint).color(theme::text_dim()));
            }
            for l in &self.agent.log {
                let text = match l {
                    Line::You(t) => mono(format!("> {t}")).color(theme::accent()),
                    Line::Agent(t) => mono(t.clone()).color(theme::text()),
                    Line::Tool(t) => mono(format!("  {t}")).color(theme::text_dim()),
                    Line::Error(t) => mono(t.clone()).color(theme::danger()),
                };
                ui.add(egui::Label::new(text).wrap().selectable(true));
            }
            if self.agent.busy() {
                ui.spinner();
            }
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let busy = self.agent.busy();
            if busy {
                if ui.button(format!("{}  Stop", ph::STOP)).clicked() {
                    self.agent.stop("Stopped");
                }
            } else if ui.add_enabled(!self.agent.input.trim().is_empty(), egui::Button::new(format!("{}  Send", ph::PAPER_PLANE_RIGHT))).clicked() {
                self.actions.push(Action::AgentSend);
            }
            let edit = egui::TextEdit::singleline(&mut self.agent.input).font(egui::TextStyle::Monospace).hint_text("Tell the agent what to add or change").desired_width(f32::INFINITY);
            let r = ui.add(edit);
            if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                if !busy {
                    self.actions.push(Action::AgentSend);
                }
                r.request_focus();
            }
            if std::mem::take(&mut self.drawer.focus) {
                r.request_focus();
            }
        });
    }

    /// Which model the assistant uses: any provider, each keeping its own model and key.
    pub(crate) fn agent_setup_window(&mut self, ctx: &egui::Context) {
        let Some(setup) = &mut self.agent_setup else { return };
        let (mut open, mut save, mut cancel) = (true, false, false);
        egui::Window::new("Agent model").open(&mut open).collapsible(false).resizable(false).default_width(460.0).anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO).show(ctx, |ui| {
            ui.label(RichText::new("The agent runs on a hosted model with your own API key, or on your own vLLM server. Keys are stored only on this computer.").color(theme::text_dim()));
            ui.add_space(8.0);
            let mut provider = setup.draft.provider.unwrap_or(BackendKind::Anthropic);
            let shown = provider;
            let mut l = setup.draft.logins.remove(&shown).unwrap_or_default();
            let before = l.clone();
            crate::app::ai_fields(ui, chat_models, &mut provider, &mut l.model, &mut l.key, &mut l.base_url);
            // Switching shows the other provider's own fields and leaves these as they were.
            let l = if provider == shown { l } else { before };
            setup.draft.logins.insert(shown, l);
            setup.draft.provider = Some(provider);
            ui.add_space(10.0);
            let row = Vec2::new(ui.available_width(), ui.spacing().interact_size.y);
            ui.allocate_ui_with_layout(row, egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let can = setup.draft.logins.get(&provider).is_some_and(|l| Model::new(provider, &l.model, &l.key, &l.base_url).ready());
                let (clicked, entered) = theme::press_on_enter(ui, can, |ui| ui.add_enabled(can, egui::Button::new(RichText::new("Connect").color(theme::on_accent())).fill(theme::accent())).clicked());
                save = clicked || entered;
                cancel = ui.button("Cancel").clicked();
            });
        });
        if save {
            if let Some(setup) = self.agent_setup.take() {
                self.settings.agent = setup.draft;
                if setup.send {
                    self.actions.push(Action::AgentSend);
                }
                self.drawer.focus = true;
            }
        } else if cancel || !open {
            self.agent_setup = None;
        }
    }

    fn caption_tab(&mut self, ui: &mut egui::Ui) {
        let mut text = self.slide().caption.clone();
        let size = ui.available_size();
        let out = egui::ScrollArea::vertical().id_salt("caption").auto_shrink([false, false]).show(ui, |ui| {
            // One box per slide, so each keeps its own cursor and undo.
            let id = egui::Id::new(("caption", self.doc_epoch, self.cur_slide));
            ui.add(egui::TextEdit::multiline(&mut text).id(id).hint_text("Write this slide's caption. It is saved with the project and isn't drawn on the page.").desired_width(f32::INFINITY).min_size(Vec2::new(0.0, size.y - 4.0)))
        });
        let r = out.inner;
        if r.changed() {
            // One undo step per visit to the box.
            if !std::mem::replace(&mut self.drawer.typing_caption, true) {
                self.commit();
            }
            self.slide_mut().caption = text;
            self.dirty = true;
        }
        if !r.has_focus() {
            self.drawer.typing_caption = false;
        }
        if std::mem::take(&mut self.drawer.focus) {
            r.request_focus();
        }
    }

    /// Replace the current slide's caption as one undoable edit.
    pub(crate) fn set_caption(&mut self, text: String) {
        if self.slide().caption != text {
            self.commit();
            self.slide_mut().caption = text;
            self.drawer.typing_caption = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drag_settles_open_or_shut() {
        let mut d = Drawer::default();
        assert_eq!(d.height, 0.0);
        d.settle(300.0);
        assert_eq!(d.height, 300.0);
        d.settle(100.0);
        assert_eq!(d.height, MIN_H);
        d.settle(40.0);
        assert_eq!(d.height, 0.0);
        d.toggle();
        assert_eq!(d.height, MIN_H);
    }
}
