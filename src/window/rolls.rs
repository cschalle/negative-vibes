//! Roll lifecycle. A change of roll has one commit point: save the old
//! document, prepare the replacement on disk, then switch the entire view.
use super::{Window, settings};
use crate::i18n::tr;
use adw::prelude::*;
use adw::subclass::prelude::ObjectSubclassIsExt;
use nv_store::{Roll, RollStore};
use std::path::{Path, PathBuf};

fn library() -> PathBuf {
    glib::user_special_dir(glib::UserDirectory::Pictures).unwrap_or_else(glib::home_dir).join("Negative Vibes")
}

fn default_name(prefix: &str) -> String {
    glib::DateTime::now_local().ok().and_then(|d| d.format("%Y-%m-%d %H-%M-%S").ok()).map_or_else(|| prefix.to_owned(), |stamp| format!("{prefix} {stamp}"))
}

impl Window {
    pub(super) fn can_change_roll(&self) -> bool {
        if self.imp().busy.get() || self.imp().analysing.get() {
            self.show_toast(tr("Wait for the current scan, import or analysis to finish"));
            return false;
        }
        true
    }

    pub(super) fn save_before_switch(&self) -> bool {
        if let Some(id) = self.imp().autosave_id.take() {
            id.remove();
        }
        self.imp().roll_root.borrow().is_none() || self.save_roll().is_some()
    }

    pub(super) fn roll_name_dialog(&self, rename: bool, guided: bool) {
        if !self.can_change_roll() {
            return;
        }
        let current = self.imp().roll.borrow().as_ref().map(|r| r.name.clone());
        let rename = rename && current.is_some();
        let initial = current.as_ref().filter(|_| rename).cloned().unwrap_or_else(|| default_name(tr("Roll")));
        let entry = gtk::Entry::builder().text(&initial).placeholder_text(tr("Roll name")).max_length(60).activates_default(true).build();
        let dialog = adw::MessageDialog::builder()
            .transient_for(self)
            .modal(true)
            .heading(if rename { tr("Rename Roll") } else { tr("New Roll") })
            .body(if rename {
                tr("Change the roll name used for exports. Its folder stays in place.")
            } else if current.is_some() {
                tr("The current roll will be saved. The new roll starts with no frames.")
            } else {
                tr("Give this roll a name to find it again later.")
            })
            .build();
        let content = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(6).build();
        let label = gtk::Label::builder().label(tr("Roll name")).xalign(0.0).css_classes(["heading"]).build();
        label.set_mnemonic_widget(Some(&entry));
        content.append(&label);
        content.append(&entry);
        let location = if rename { self.imp().roll_root.borrow().clone().unwrap_or_else(library) } else { library() };
        content.append(
            &gtk::Label::builder()
                .label(location.display().to_string())
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::Middle)
                .tooltip_text(location.display().to_string())
                .css_classes(["caption", "dim-label"])
                .build(),
        );
        dialog.set_extra_child(Some(&content));
        dialog.add_response("cancel", tr("Cancel"));
        dialog.add_response(
            "ok",
            if rename {
                tr("Rename")
            } else if current.is_some() {
                tr("Save and Create")
            } else {
                tr("Create Roll")
            },
        );
        dialog.set_response_appearance("ok", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("ok"));
        dialog.set_close_response("cancel");
        let weak = dialog.downgrade();
        entry.connect_changed(move |entry| {
            if let Some(dialog) = weak.upgrade() {
                dialog.set_response_enabled("ok", !entry.text().trim().is_empty());
            }
        });
        let weak = self.downgrade();
        let input = entry.clone();
        dialog.connect_response(Some("ok"), move |_, _| {
            let Some(win) = weak.upgrade() else { return };
            let name = input.text();
            if !win.can_change_roll() || name.trim().is_empty() {
                return;
            }
            if rename {
                win.rename_roll(name.trim());
            } else if win.create_named_roll(&library(), name.trim(), false) && guided {
                win.open_guided();
            }
        });
        dialog.present();
        entry.grab_focus();
        entry.select_region(0, -1);
    }

    fn rename_roll(&self, name: &str) {
        let old = self.imp().roll.borrow_mut().as_mut().map(|r| std::mem::replace(&mut r.name, name.to_owned()));
        if self.save_roll().is_none()
            && let (Some(roll), Some(old)) = (self.imp().roll.borrow_mut().as_mut(), old)
        {
            roll.name = old;
        }
        self.update_roll_title();
    }

    pub(super) fn update_roll_title(&self) {
        let Some(name) = self.imp().roll.borrow().as_ref().map(|r| r.name.clone()) else { return };
        if let Some(t) = self.imp().header_title.borrow().as_ref() {
            t.set_title(&name);
        }
        if let Some(t) = self.imp().roll_label.borrow().as_ref() {
            t.set_label(&name);
            t.set_tooltip_text(Some(&name));
        }
    }

    pub(super) fn create_roll_folder(&self, prefix: &str, automatic: bool) -> bool {
        self.create_named_roll(&library(), &default_name(prefix), automatic)
    }

    pub(super) fn create_named_roll(&self, parent: &Path, name: &str, automatic: bool) -> bool {
        if !self.can_change_roll() || !self.save_before_switch() {
            return false;
        }
        let created = RollStore::create(parent, name).and_then(|mut store| {
            let prefs = self.imp().prefs.borrow();
            let settings = &mut store.roll.settings;
            settings.export = prefs.export.clone();
            settings.resolution_dpi = Some(if automatic { self.imp().scan_dpi.get() } else { prefs.scan_dpi });
            settings.with_ir = Some(if automatic { self.imp().with_ir.get() } else { prefs.scan_ir });
            settings.samples = Some(if automatic { self.imp().samples.get() } else { prefs.samples });
            settings.long_exposure = if automatic { self.imp().long_exposure.get() } else { prefs.long_exposure };
            if let Some(profile) = prefs.scanner_profile.as_deref().and_then(|n| nv_calibrate::load_profile(n).ok()) {
                settings.process.input = Some(profile);
            }
            if self.imp().roll.borrow().is_none()
                && let Some(params) = self.imp().proc_params.borrow().as_ref()
            {
                settings.process.image_type = Some(params.image_type);
                settings.process.profile = Some(params.profile.id.clone());
            }
            store.save()?;
            Ok(store)
        });
        match created {
            Ok(store) => {
                let root = store.root().to_owned();
                self.switch_roll(store.roll, root, automatic);
                true
            }
            Err(e) => {
                self.show_error(tr("The roll folder could not be created"), &e.to_string());
                false
            }
        }
    }

    fn switch_roll(&self, roll: Roll, root: PathBuf, automatic: bool) {
        let imp = self.imp();
        if !automatic {
            self.end_batch();
            self.close_guide();
            self.take_advance();
            imp.advance_pending.set(false);
            imp.raw_only.set(false);
            imp.batch_raw_only.set(false);
        }
        if let Some(toast) = imp.notification.take() {
            toast.dismiss();
        }
        imp.immich_album.take();
        imp.preview_view.borrow_mut().clear();
        imp.scan_target.set(None);
        imp.scan_area.set(None);
        imp.stroke_points.borrow_mut().clear();
        imp.histories.replace(Self::load_histories(&root));
        imp.history.replace(Default::default());
        imp.history_key.set(0);
        imp.roll.replace(Some(roll));
        imp.roll_root.replace(Some(root));
        self.select_only(None);
        self.update_roll_title();
        self.show_opened_roll();
        let mut params = settings::base_params();
        if let Some(roll) = imp.roll.borrow().as_ref() {
            roll.settings.process.apply_to(&mut params);
        }
        self.sync_widgets(&params);
        imp.proc_params.replace(Some(params));
        self.fill_resolutions();
        self.update_dust_availability();
    }

    pub(super) fn open_roll_dialog(&self) {
        if !self.can_change_roll() {
            return;
        }
        let dialog = gtk::FileDialog::builder().title(tr("Open Roll")).modal(true).build();
        if library().is_dir() {
            dialog.set_initial_folder(Some(&gio::File::for_path(library())));
        }
        let weak = self.downgrade();
        dialog.select_folder(Some(self), None::<&gio::Cancellable>, move |result| {
            let Some(win) = weak.upgrade() else { return };
            match result {
                Ok(file) => {
                    if let Some(path) = file.path() {
                        win.open_roll_at(&path);
                    }
                }
                Err(e) if e.matches(gtk::DialogError::Dismissed) => {}
                Err(e) => win.show_error(tr("The roll could not be opened"), &e.to_string()),
            }
        });
    }

    pub(super) fn open_roll_at(&self, path: &Path) {
        if !self.can_change_roll() || !self.save_before_switch() {
            return;
        }
        match RollStore::open(path) {
            Ok(store) => self.switch_roll(store.roll, path.to_owned(), false),
            Err(e) => self.show_error(tr("The roll could not be opened"), &e.to_string()),
        }
    }
}
