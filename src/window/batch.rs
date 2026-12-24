//! Scanning more than one frame: Scan Selected, Scan All, Scan Raw Only, and
//! Stop. A batch is a list of frames, each scanned in turn inside its own
//! rectangle of the preview. On a manual-advance scanner there is only ever
//! one frame in the window, so a batch there is a loop: scan, ask the user to
//! move the holder, preview and scan again, until they stop (DESIGN.md §5.7).

use crate::i18n::tr;
use adw::prelude::*;
use adw::subclass::prelude::ObjectSubclassIsExt;

use super::{Window, scan_settings::dpi_label};
use crate::canvas_geom as geom;

/// One-frame holders need a new preview even for a full scan.
/// Keep the action and its running status in agreement.
fn preview_steps(preview: u32, scan: Option<u32>) -> String {
    let preview = dpi_label(preview);
    match scan {
        None => format!("{} · {preview}", tr("Preview only")),
        Some(dpi) => format!("{} {preview} → {} {}", tr("Preview"), tr("Final scan"), dpi_label(dpi)),
    }
}

pub struct AdvanceBanner {
    bar: gtk::Revealer,
    preview: gtk::Button,
    scan: gtk::Button,
}

impl Window {
    pub(super) fn build_advance_banner(&self) -> gtk::Revealer {
        let body = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(5).css_classes(["toolbar", "background"]).build();
        let title = gtk::Label::builder().label(tr("Move the holder to the next frame")).wrap(true).justify(gtk::Justification::Center).build();
        body.append(&title);
        let actions = gtk::Box::builder().spacing(8).halign(gtk::Align::Center).build();
        let preview = gtk::Button::new();
        let scan = gtk::Button::new();
        scan.add_css_class("suggested-action");
        for (button, full) in [(&preview, false), (&scan, true)] {
            actions.append(button);
            let weak = self.downgrade();
            button.connect_clicked(move |_| {
                let Some(win) = weak.upgrade() else { return };
                let imp = win.imp();
                if imp.busy.get() || !win.device_ready() || !win.advancing() {
                    return;
                }
                imp.auto_scan_next.set(full);
                imp.batch_raw_only.set(false);
                win.start_preview();
            });
        }
        body.append(&actions);
        let bar = gtk::Revealer::builder().child(&body).build();
        self.imp().advance_banner.replace(Some(AdvanceBanner { bar: bar.clone(), preview, scan }));
        bar
    }

    pub(super) fn show_advance_banner(&self) {
        if self.imp().manual_advance.get()
            && let Some(banner) = self.imp().advance_banner.borrow().as_ref()
        {
            banner.bar.set_reveal_child(true);
            self.refresh_advance_banner();
            self.update_scan_controls();
        }
    }

    pub(super) fn refresh_advance_banner(&self) {
        let banner = self.imp().advance_banner.borrow();
        let Some(banner) = banner.as_ref().filter(|b| b.bar.reveals_child()) else { return };
        let preview = self.preview_dpi();
        let full = preview_steps(preview, Some(self.scan_dpi()));
        banner.preview.set_visible(!self.imp().batch_loop.get());
        for (button, text) in [(&banner.preview, preview_steps(preview, None)), (&banner.scan, full.clone())] {
            button.set_label(&text);
            if let Some(label) = button.child().and_downcast::<gtk::Label>() {
                label.set_wrap(true);
                label.set_justify(gtk::Justification::Center);
            }
        }
        if let Some(scan) = self.imp().scan_btn.borrow().as_ref() {
            scan.set_tooltip_text(Some(&format!("{} · {full}", tr("Next Frame"))));
        }
    }

    pub(super) fn advancing(&self) -> bool {
        self.imp().advance_banner.borrow().as_ref().is_some_and(|b| b.bar.reveals_child())
    }

    // Both the banner and the header must reserve a fresh frame, even when
    // an earlier preview is selected for editing.
    pub(super) fn take_advance(&self) -> bool {
        let banner = self.imp().advance_banner.borrow();
        let Some(banner) = banner.as_ref().filter(|b| b.bar.reveals_child()) else { return false };
        banner.bar.set_reveal_child(false);
        if let Some(scan) = self.imp().scan_btn.borrow().as_ref() {
            scan.set_tooltip_text(Some(tr("Scan the current frame (Ctrl+Return)")));
        }
        true
    }

    pub(super) fn preview_status(&self) -> String {
        let full = self.imp().auto_scan_next.get() || self.imp().calibrate_after_scan.get();
        preview_steps(self.imp().acquisition_dpi.get(), full.then(|| self.final_scan_dpi()))
    }

    /// Register the scan actions: the Scan button's menu and its shortcuts.
    pub(super) fn setup_batch(&self) {
        let actions: [(&str, fn(&Window)); 4] =
            [("scan-selected", |w| w.scan_selected(false)), ("scan-all", |w| w.scan_all()), ("scan-raw-only", |w| w.scan_selected(true)), ("stop", |w| w.stop())];
        for (name, f) in actions {
            let action = gio::SimpleAction::new(name, None);
            let weak = self.downgrade();
            action.connect_activate(move |_, _| {
                if let Some(win) = weak.upgrade() {
                    f(&win);
                }
            });
            self.add_action(&action);
        }
    }

    /// Scan the frame on the canvas, inside the rectangle drawn on it.
    /// `raw_only` keeps the raw scan and skips the export that would follow.
    pub(super) fn scan_selected(&self, raw_only: bool) {
        let imp = self.imp();
        if imp.busy.get() {
            return;
        }
        self.outside_guide();
        let selection = self.selected_indices();
        if selection.len() > 1 {
            if imp.manual_advance.get() {
                self.show_toast(tr("This scanner takes one frame at a time. Select the frame in the holder."));
                return;
            }
            if !self.device_ready() {
                self.show_toast(tr("No scanner is ready"));
                return;
            }
            let frames: Vec<_> = imp.roll.borrow().as_ref().map(|r| r.frames_to_scan()).unwrap_or_default().into_iter().filter(|idx| selection.contains(idx)).collect();
            if frames.is_empty() {
                self.show_toast(tr("No previewed frames left to scan"));
                return;
            }
            imp.batch_loop.set(false);
            imp.batch_raw_only.set(raw_only);
            imp.raw_only.set(raw_only);
            imp.batch_total.set(frames.len() as u32);
            imp.batch_done.set(0);
            *imp.batch.borrow_mut() = frames.into();
            self.scan_next_in_batch();
            return;
        }
        if !(imp.preview_ready.get() || self.advancing()) || !self.device_ready() {
            self.show_toast(tr("Preview the film first"));
            return;
        }
        imp.batch.borrow_mut().clear();
        imp.batch_loop.set(false);
        imp.batch_raw_only.set(raw_only);
        self.start_final_scan();
    }

    /// Scan every previewed frame that has no scan yet; on a manual-advance
    /// scanner, scan this one and keep going as the user advances the holder.
    pub(super) fn scan_all(&self) {
        let imp = self.imp();
        if imp.busy.get() {
            return;
        }
        self.outside_guide();
        if !self.device_ready() {
            self.show_toast(tr("No scanner is ready"));
            return;
        }
        imp.batch_raw_only.set(false);
        imp.raw_only.set(false);
        if imp.manual_advance.get() {
            if !(imp.preview_ready.get() || self.advancing()) {
                self.show_toast(tr("Preview the film first"));
                return;
            }
            imp.batch_loop.set(true);
            imp.batch_done.set(0);
            self.start_final_scan();
            return;
        }

        let frames = imp.roll.borrow().as_ref().map(|r| r.frames_to_scan()).unwrap_or_default();
        if frames.is_empty() {
            self.show_toast(tr("No previewed frames left to scan"));
            return;
        }
        imp.batch_loop.set(false);
        imp.batch_total.set(frames.len() as u32);
        imp.batch_done.set(0);
        *imp.batch.borrow_mut() = frames.into();
        self.scan_next_in_batch();
    }

    /// Scan the next frame of the batch inside its own rectangle.
    fn scan_next_in_batch(&self) {
        let imp = self.imp();
        let Some(idx) = imp.batch.borrow_mut().pop_front() else { return };

        // The crop is in preview pixels; the scanner wants fractions of its window.
        let area = imp.roll.borrow().as_ref().and_then(|r| r.frame(idx)).and_then(|f| {
            let [w, h] = f.preview_size?;
            let r = geom::crop_to_rect(f.geometry.crop?, w, h)?;
            Some(r)
        });
        let n = imp.batch_done.get() + 1;
        self.show_toast(&tr_format!("Scanning frame {idx} ({n} of {})", imp.batch_total.get(), idx = idx, n = n));
        self.start_final_scan_of(idx, area);
    }

    /// A frame has been scanned and saved: the next step of the batch, if any.
    /// Called once the scanner is free again.
    pub(super) fn continue_batch(&self) {
        let imp = self.imp();
        imp.batch_done.set(imp.batch_done.get() + 1);
        if !imp.batch.borrow().is_empty() {
            self.scan_next_in_batch();
        } else if imp.batch_total.get() > 0 {
            let n = imp.batch_total.replace(0);
            imp.batch_done.set(0);
            self.show_toast(&tr_format!("Scanned {n} frames", n = n));
        }
        // A manual-advance loop waits for the user: the banner is already up.
    }

    /// The batch is over, because of an error or a stop.
    pub(super) fn end_batch(&self) {
        let imp = self.imp();
        imp.batch.borrow_mut().clear();
        if imp.batch_loop.replace(false) {
            self.refresh_advance_banner();
        }
        imp.batch_total.set(0);
        imp.auto_scan_next.set(false);
        imp.calibrate_after_scan.set(false);
    }

    /// Stop whatever the scanner is doing, and the batch with it.
    pub(super) fn stop(&self) {
        self.end_batch();
        self.imp().raw_only.set(false);
        if let Some(app) = self.application() {
            app.activate_action("cancel-scan", None);
        }
    }
}

#[cfg(test)]
pub(super) fn check_advance_buttons(win: &Window) {
    use super::imp::ScanKind;
    use super::workflow_tests::{feed_image, snapshot, wait_for};
    use nv_acquire::ScanEvent;

    let imp = win.imp();
    let (preview, scan) = {
        let binding = imp.advance_banner.borrow();
        let banner = binding.as_ref().unwrap();
        (banner.preview.clone(), banner.scan.clone())
    };
    imp.roll.borrow_mut().as_mut().unwrap().settings.export.after_scan = false;
    win.set_scan_dpi(1800);
    win.show_advance_banner();
    wait_for(|| imp.advance_banner.borrow().as_ref().unwrap().bar.is_child_revealed());
    assert!(preview.is_visible() && scan.is_visible());
    assert!(scan.label().unwrap().contains(&dpi_label(1800)));
    win.set_scan_dpi(3600);
    assert_eq!(scan.label().as_deref(), Some(preview_steps(900, Some(3600)).as_str()));
    snapshot(win, "next-frame");

    preview.emit_clicked();
    assert_eq!(imp.scan_target.get(), Some(3));
    assert!(!imp.next_frame_btn.borrow().as_ref().unwrap().is_sensitive());
    assert!(!imp.auto_scan_next.get());
    feed_image(win, 65);
    win.handle_scan_event(ScanEvent::ScanDone);
    wait_for(|| !imp.busy.get() || imp.scan_kind.get() == ScanKind::Final);
    assert!(imp.preview_ready.get() && !imp.busy.get());
    assert_eq!(imp.roll.borrow().as_ref().unwrap().frame(3).unwrap().preview_dpi, Some(900));

    win.show_advance_banner();
    scan.emit_clicked();
    assert_eq!(imp.scan_target.get(), Some(4));
    assert!(imp.auto_scan_next.get());
    feed_image(win, 75);
    win.select_frame(1);
    wait_for(|| win.has_image());
    win.handle_scan_event(ScanEvent::ScanDone);
    wait_for(|| imp.scan_kind.get() == ScanKind::Final);
    assert_eq!(imp.scan_target.get(), Some(4));
    assert_eq!(imp.acquisition_dpi.get(), 3600);
    assert!(imp.progress_label.borrow().as_ref().unwrap().text().contains(&dpi_label(3600)));
    feed_image(win, 95);
    win.handle_scan_event(ScanEvent::ScanDone);
    wait_for(|| !imp.busy.get());
    assert_eq!(win.selected(), Some(1));

    // The main Scan action also advances safely while an older scan is on screen.
    assert!(win.advancing() && imp.scan_btn.borrow().as_ref().unwrap().is_sensitive());
    gio::prelude::ActionGroupExt::activate_action(win, "scan-selected", None);
    assert_eq!(imp.scan_target.get(), Some(5));
    assert!(imp.auto_scan_next.get());
    win.handle_scan_event(ScanEvent::Cancelled);
    assert!(!win.advancing() && !imp.auto_scan_next.get());

    imp.batch_loop.set(true);
    win.show_advance_banner();
    wait_for(|| imp.advance_banner.borrow().as_ref().unwrap().bar.is_child_revealed());
    assert!(!preview.is_visible() && scan.is_visible());
    scan.emit_clicked();
    assert!(imp.auto_scan_next.get());
    win.scanner_not_ready();
    assert!(!imp.batch_loop.get() && !imp.auto_scan_next.get());

    win.show_advance_banner();
    let root = imp.roll_root.borrow().clone().unwrap();
    assert!(win.create_named_roll(root.parent().unwrap(), "Next", false));
    assert!(!win.advancing());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_actions_distinguish_the_following_scan_even_at_equal_resolution() {
        let preview = preview_steps(900, None);
        assert!(preview.contains(tr("Preview only")) && preview.contains(&dpi_label(900)));
        assert!(!preview.contains(tr("Final scan")));
        let full = preview_steps(900, Some(3600));
        let (first, second) = full.split_once('→').unwrap();
        assert!(first.contains(tr("Preview")) && first.contains(&dpi_label(900)));
        assert!(second.contains(tr("Final scan")) && second.contains(&dpi_label(3600)));
        assert_ne!(preview, preview_steps(900, Some(900)));
    }
}
