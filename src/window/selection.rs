//! The focused frame supplies the canvas. Operations that make sense on
//! several negatives use the selection, in the same order as the sidebar.
use super::Window;
use crate::i18n::tr;
use adw::prelude::*;
use adw::subclass::prelude::ObjectSubclassIsExt;
use gtk::gdk;
use nv_process::Settings;

#[derive(Clone)]
struct State {
    index: u32,
    id: String,
    settings: Settings,
    orientation: nv_process::Orientation,
    angle: f32,
    rating: Option<i8>,
}

/// A grouped undo restores distinct initial settings for each frame. It never
/// restores a frame's file or scan state: a scan may have finished meanwhile.
#[derive(Default)]
pub struct GroupHistory {
    undo: Vec<Vec<State>>,
    redo: Vec<Vec<State>>,
}

impl Window {
    pub(super) fn selected_indices(&self) -> Vec<u32> {
        self.imp().selected_frames.borrow().clone()
    }

    pub(super) fn select_only(&self, idx: Option<u32>) {
        self.set_selection(idx.into_iter().collect(), idx);
    }

    pub(super) fn set_selection(&self, frames: Vec<u32>, focus: Option<u32>) {
        let imp = self.imp();
        let multi = frames.len() > 1;
        let same_focus = self.selected() == focus && focus.is_some();
        if *imp.selected_frames.borrow() != frames {
            imp.group_history.replace(GroupHistory::default());
        }
        let count = frames.len();
        imp.selected_frames.replace(frames);
        imp.selected_frame.replace(focus);
        // Extending a selection need not change the image on the canvas.
        // Refresh the infrared guard even when no new image will be loaded.
        if same_focus {
            self.update_dust_availability();
            self.update_scan_size();
        }
        if let Some(label) = imp.selection_label.borrow().as_ref() {
            label.set_label(&if multi { tr_format!("{count} selected", count = count) } else { tr("Frames").to_owned() });
        }
        if let Some((roll, frame)) = imp.scope_buttons.borrow().as_ref() {
            if multi {
                frame.set_active(true);
            }
            roll.set_sensitive(!multi);
            frame.set_label(if multi { tr("Selection") } else { tr("Film frame") });
            frame.set_tooltip_text(Some(if multi { tr("Edits apply to selected frames only") } else { tr("Edits apply to this frame only") }));
        }
        for name in ["rename-frame", "toggle-view", "copy-look"] {
            if let Some(action) = self.lookup_action(name).and_downcast::<gio::SimpleAction>() {
                action.set_enabled(count == 1);
            }
        }
    }

    pub(super) fn sync_list_selection(&self) {
        let Some(list) = self.imp().frame_list.borrow().clone() else { return };
        let targets = self.selected_indices();
        self.imp().suppress_select.set(true);
        if let Some(roll) = self.imp().roll.borrow().as_ref() {
            for (i, frame) in roll.frames.iter().enumerate() {
                if let Some(row) = list.row_at_index(i as i32) {
                    let wanted = targets.contains(&frame.index);
                    if wanted && !row.is_selected() {
                        list.select_row(Some(&row));
                    } else if !wanted && row.is_selected() {
                        list.unselect_row(&row);
                    }
                }
            }
        }
        self.imp().suppress_select.set(false);
    }

    pub(super) fn setup_selection(&self, list: &gtk::ListBox, host: &gtk::Box, menu: &gio::Menu) {
        // In multiple mode GTK's single-click activation adds the row before
        // moving focus. Use native selection instead: click replaces, Ctrl
        // toggles, Shift extends, and the focused row supplies the canvas.
        list.set_activate_on_single_click(false);
        let weak = self.downgrade();
        list.connect_selected_rows_changed(move |list| {
            let Some(win) = weak.upgrade() else { return };
            if win.imp().suppress_select.get() {
                return;
            }
            let frames: Vec<_> = list.selected_rows().iter().filter_map(|row| win.frame_index_at(row.index() as usize)).collect();
            let previous = win.selected();
            let old = win.selected_indices();
            let focus = list
                .focus_child()
                .and_downcast::<gtk::ListBoxRow>()
                .and_then(|row| win.frame_index_at(row.index() as usize))
                .filter(|i| frames.contains(i))
                .or_else(|| frames.iter().copied().find(|i| !old.contains(i)))
                .or_else(|| previous.filter(|i| frames.contains(i)))
                .or_else(|| frames.first().copied());
            win.set_selection(frames, focus);
            if previous != focus {
                if let Some(idx) = focus {
                    win.load_selected_frame(idx);
                } else {
                    win.clear_canvas();
                }
            }
        });

        // Parent the popover outside the list. Rebuilding thumbnail rows
        // while it is open must not destroy the menu or change its target.
        let popup = {
            let (weak, host, menu) = (self.downgrade(), host.downgrade(), menu.clone());
            move |list: &gtk::ListBox, x: f64, y: f64| {
                let (Some(win), Some(host), Some(row)) = (weak.upgrade(), host.upgrade(), list.row_at_y(y as i32)) else { return };
                let Some(idx) = win.frame_index_at(row.index() as usize) else { return };
                if !win.selected_indices().contains(&idx) {
                    win.select_frame(idx);
                }
                let Some(point) = list.compute_point(&host, &gtk::graphene::Point::new(x as f32, y as f32)) else { return };
                let popover = gtk::PopoverMenu::from_model(Some(&menu));
                popover.set_has_arrow(false);
                popover.set_parent(&host);
                popover.set_pointing_to(Some(&gdk::Rectangle::new(point.x() as i32, point.y() as i32, 1, 1)));
                // GTK closes the menu before resolving the item's win.*
                // action through its parents. Keep that chain until idle.
                popover.connect_closed(|popover| {
                    let popover = popover.clone();
                    glib::idle_add_local_once(move || popover.unparent());
                });
                popover.popup();
            }
        };
        let click = gtk::GestureClick::builder().button(gdk::BUTTON_SECONDARY).propagation_phase(gtk::PropagationPhase::Capture).build();
        let open = popup.clone();
        click.connect_pressed(move |gesture, _, x, y| {
            if let Some(list) = gesture.widget().and_downcast::<gtk::ListBox>() {
                gesture.set_state(gtk::EventSequenceState::Claimed);
                open(&list, x, y);
            }
        });
        list.add_controller(click);
        let keys = gtk::EventControllerKey::new();
        keys.connect_key_pressed(move |controller, key, _, mods| {
            if (key == gdk::Key::Menu || (key == gdk::Key::F10 && mods.contains(gdk::ModifierType::SHIFT_MASK)))
                && let Some(list) = controller.widget().and_downcast::<gtk::ListBox>()
                && let Some(row) = list.focus_child().and_downcast::<gtk::ListBoxRow>().or_else(|| list.selected_rows().first().cloned())
            {
                popup(&list, f64::from(row.width()) / 2.0, f64::from(row.allocation().y() + row.height() / 2));
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        list.add_controller(keys);
    }

    pub(super) fn setup_reference(&self) {
        let actions: [(&str, fn(&Window)); 4] = [
            ("copy-look", |w| w.copy_adjustments()),
            ("paste-look", |w| w.paste_adjustments()),
            ("lock-film-base", |w| w.lock_film_base(true)),
            ("unlock-film-base", |w| w.lock_film_base(false)),
        ];
        for (name, f) in actions {
            let action = gio::SimpleAction::new(name, None);
            action.set_enabled(name != "paste-look");
            let weak = self.downgrade();
            action.connect_activate(move |_, _| {
                if let Some(win) = weak.upgrade() {
                    f(&win);
                }
            });
            self.add_action(&action);
        }
    }

    fn copy_adjustments(&self) {
        let Some(idx) = self.selected() else { return };
        self.imp().copied_look.replace(Some(self.effective_params(idx)));
        if let Some(action) = self.lookup_action("paste-look").and_downcast::<gio::SimpleAction>() {
            action.set_enabled(true);
        }
        self.show_toast(tr("Adjustments copied. Select the destination frames and paste."));
    }

    /// The reference supplies the look, never the geometry, scanner input,
    /// dust masks or measurements taken from this particular exposure.
    fn paste_adjustments(&self) {
        let Some(reference) = self.imp().copied_look.borrow().clone() else { return };
        let targets = self.selected_indices();
        if targets.is_empty() {
            return;
        }
        self.remember_group();
        for &idx in &targets {
            let mut diff = Settings::diff(&self.effective_params(idx), &reference);
            diff.take_strokes();
            diff.film_base = None;
            diff.d_max = None;
            diff.cast_fit = None;
            diff.input = None;
            if let Some(f) = self.imp().roll.borrow_mut().as_mut().and_then(|r| r.frame_mut(idx)) {
                f.overrides.merge(&diff);
            }
        }
        if self.has_image() {
            self.load_params_for(self.selected());
        }
        self.spawn_thumbnails(targets);
        self.schedule_autosave();
        self.show_toast(tr("Adjustments applied to the selection"));
    }

    fn lock_film_base(&self, lock: bool) {
        let base = if lock {
            let Some(base) = self.imp().proc_params.borrow().as_ref().and_then(|p| p.conversion.film_base).filter(|_| self.has_image()) else {
                self.show_toast(tr("Preview the film first"));
                return;
            };
            Some(base)
        } else {
            None
        };
        if let Some(roll) = self.imp().roll.borrow_mut().as_mut() {
            roll.settings.process.film_base = base;
            for frame in &mut roll.frames {
                frame.overrides.film_base = None;
            }
        } else {
            return;
        }
        self.imp().group_history.take();
        self.load_params_for(self.selected());
        self.schedule_autosave();
        self.spawn_thumbnails(self.all_frame_indices());
        self.show_toast(if lock { tr("Film base fixed for this roll") } else { tr("Automatic film base restored") });
    }

    fn group_snapshot(&self) -> Vec<State> {
        let roll = self.imp().roll.borrow();
        self.selected_indices()
            .into_iter()
            .filter_map(|index| {
                let frame = roll.as_ref()?.frame(index)?;
                Some(State {
                    index,
                    id: frame.id.clone(),
                    settings: frame.overrides.clone(),
                    orientation: self.orientation_of(index),
                    angle: frame.geometry.angle,
                    rating: frame.rating,
                })
            })
            .collect()
    }

    pub(super) fn remember_group(&self) {
        if self.imp().selected_frames.borrow().len() <= 1 {
            return;
        }
        let mut history = self.imp().group_history.borrow_mut();
        history.redo.clear();
        history.undo.push(self.group_snapshot());
        if history.undo.len() > 50 {
            history.undo.remove(0);
        }
    }

    pub(super) fn group_undo(&self, redo: bool) -> bool {
        if self.imp().selected_frames.borrow().len() <= 1 {
            return false;
        }
        let mut history = self.imp().group_history.borrow_mut();
        let Some(states) = (if redo { history.redo.pop() } else { history.undo.pop() }) else { return true };
        let now = self.group_snapshot();
        if redo {
            history.undo.push(now)
        } else {
            history.redo.push(now)
        };
        drop(history);
        if let Some(roll) = self.imp().roll.borrow_mut().as_mut() {
            for state in states {
                let Some(f) = roll.frame_mut(state.index).filter(|f| f.id == state.id) else { continue };
                f.overrides = state.settings;
                f.geometry.rotation = state.orientation.rotation;
                f.geometry.flip_h = state.orientation.flip_h;
                f.geometry.flip_v = state.orientation.flip_v;
                f.geometry.angle = state.angle;
                f.rating = state.rating;
            }
        }
        self.load_params_for(self.selected());
        self.rebuild_frame_list();
        self.spawn_thumbnails(self.selected_indices());
        self.schedule_autosave();
        true
    }
}
