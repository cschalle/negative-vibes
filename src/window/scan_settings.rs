//! Scan resolution and its live file size (F§9), and the Preferences window
//! that sets what a new roll starts with.

use crate::i18n::tr;
use adw::prelude::*;
use adw::subclass::prelude::ObjectSubclassIsExt;

use super::Window;
use crate::prefs::Prefs;

/// Above this, the memory several passes need is more than a typical machine has.
const MAX_PASSES_DPI: u32 = 3600;

/// Resolutions offered when the scanner has not said what it can do.
const FALLBACK_DPI: [u32; 6] = [300, 600, 1200, 2400, 3600, 7200];

pub(super) fn dpi_label(dpi: u32) -> String {
    tr_format!("{dpi} ppi", dpi = dpi)
}

pub(super) fn infrared_warning() -> &'static str {
    tr("Infrared is only available for colour negatives. Use software dust removal.")
}

pub(super) fn infrared_description() -> &'static str {
    tr("For dust and scratch removal on colour negatives only. Adds a second pass.")
}

/// "11.8 MB" or "482 MB": a size a person can read.
pub fn human_bytes(b: u64) -> String {
    let mb = b as f64 / (1024.0 * 1024.0);
    if mb >= 100.0 {
        format!("{mb:.0} MB")
    } else if mb >= 1.0 {
        format!("{mb:.1} MB")
    } else {
        format!("{:.0} kB", b as f64 / 1024.0)
    }
}

/// Pixels and bytes of a scan of `window_mm` (or the part `area` of it) at `dpi`,
/// 16-bit RGB: what the live size shows (F§9 "2400ppi 24 MB").
pub fn scan_size(window_mm: [f64; 2], area: Option<[f64; 4]>, dpi: u32) -> (u32, u32, u64) {
    let (fw, fh) = match area {
        Some(a) => ((a[2] - a[0]).clamp(0.0, 1.0), (a[3] - a[1]).clamp(0.0, 1.0)),
        None => (1.0, 1.0),
    };
    let px = |mm: f64, frac: f64| ((mm / 25.4 * dpi as f64 * frac).round() as u32).max(1);
    let (w, h) = (px(window_mm[0], fw), px(window_mm[1], fh));
    (w, h, w as u64 * h as u64 * 3 * 2)
}

impl Window {
    pub(super) fn use_scanner(&self, first: &nv_device::DeviceCapabilities) {
        *self.imp().device_resolutions.borrow_mut() = first.resolutions.clone();
        self.imp().film_window_mm.set(first.film_window_mm);
        self.imp().device_ir.set(first.ir != nv_device::IrStyle::None);
        self.imp().device_buttons.set(!first.buttons.is_empty());
        if let Some(r) = self.imp().ir_row.borrow().as_ref() {
            r.set_visible(self.imp().device_ir.get());
        }
        self.imp().device_exposure.set(first.exposure_option.as_deref().is_some_and(|n| n.starts_with("exposure")));
        self.update_passes_rows();
        self.fill_resolutions();
        let manual = first.holder == nv_device::HolderKind::ManualAdvance;
        self.imp().manual_advance.set(manual);
        if !manual {
            self.take_advance();
        }
        if let Some(b) = self.imp().detect_btn.borrow().as_ref() {
            b.set_visible(!manual);
        }
        if let Some(b) = self.imp().next_frame_btn.borrow().as_ref() {
            b.set_visible(manual);
        }
        if !self.has_image() {
            self.set_page("insert-film");
        }
        self.imp().scanner_name.replace(format!("{} {}", first.vendor, first.model).trim().to_owned());
        *self.imp().scan_state.borrow_mut() = super::imp::ScanUiState::Ready { device_name: first.device_name.clone() };
        if let Some(t) = self.imp().header_title.borrow().as_ref() {
            t.set_subtitle(&format!("{} {}", first.vendor, first.model));
        }
        self.update_scan_controls();
        self.refresh_button_watch();
    }

    pub(super) fn scanner_dialog(&self, devices: Vec<nv_device::DeviceCapabilities>, selected: usize) {
        use nv_device::IrStyle;
        let dialog = adw::MessageDialog::builder().transient_for(self).modal(true).heading(tr("Choose a Scanner")).build();
        let body = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(12).build();
        let list = gtk::StringList::new(&[]);
        for device in &devices {
            list.append(format!("{} {}", device.vendor, device.model).trim());
        }
        let picker = gtk::DropDown::builder().model(&list).selected(selected as u32).build();
        let details = gtk::Label::builder().xalign(0.).wrap(true).wrap_mode(gtk::pango::WrapMode::WordChar).max_width_chars(38).css_classes(["caption", "dim-label"]).build();
        let recommended = gtk::CheckButton::new();
        if let Some(label) = recommended.child().and_downcast::<gtk::Label>() {
            label.set_wrap(true);
        }
        body.append(&picker);
        body.append(&details);
        body.append(&recommended);
        let devices = std::rc::Rc::new(devices);
        let sync = {
            let (devices, recommended) = (devices.clone(), recommended.clone());
            move |p: &gtk::DropDown| {
                let Some(d) = devices.get(p.selected() as usize) else { return };
                let ir = match d.ir {
                    IrStyle::SeparateScan => tr("Separate infrared pass"),
                    IrStyle::MultiFrame | IrStyle::Rgbi => tr("Infrared channel available"),
                    IrStyle::None => tr("No infrared channel reported"),
                };
                let dpi = d.resolutions.iter().map(|n| dpi_label(*n)).collect::<Vec<_>>().join(" · ");
                details.set_label(&format!(
                    "{}
{ir}
{dpi}",
                    d.device_name
                ));
                recommended.set_active(false);
                recommended.set_visible(d.recommended_dpi.is_some_and(|n| d.resolutions.contains(&n)));
                if let Some(dpi) = d.recommended_dpi {
                    recommended.set_label(Some(&tr_format!("Use recommended resolution ({dpi} ppi)", dpi = dpi)));
                }
            }
        };
        sync(&picker);
        picker.connect_selected_notify(sync);
        dialog.set_extra_child(Some(&body));
        dialog.add_response("cancel", tr("Cancel"));
        dialog.add_response("use", tr("Use Scanner"));
        dialog.set_response_appearance("use", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("use"));
        dialog.set_close_response("cancel");
        let weak = self.downgrade();
        dialog.connect_response(Some("use"), move |_, _| {
            let Some(win) = weak.upgrade().filter(|w| !w.imp().busy.get()) else { return };
            let Some(scanner) = devices.get(picker.selected() as usize) else { return };
            win.use_scanner(scanner);
            if recommended.is_active()
                && let Some(dpi) = scanner.recommended_dpi
            {
                win.set_scan_dpi(dpi);
                win.fill_resolutions();
            }
        });
        dialog.present();
    }
    /// The resolution for the next final scan: the roll's, else the session's.
    pub fn scan_dpi(&self) -> u32 {
        let requested = self.imp().roll.borrow().as_ref().and_then(|r| r.settings.resolution_dpi).unwrap_or_else(|| self.imp().scan_dpi.get());
        super::guided_ui::fit_dpi(&self.imp().device_resolutions.borrow(), requested)
    }

    /// An inspector change affects every selected frame. A mixed selection
    /// cannot enable infrared, even if the focused negative supports it.
    pub(super) fn selection_allows_ir(&self) -> bool {
        let imp = self.imp();
        if !imp.proc_params.borrow().as_ref().is_some_and(|p| p.image_type.supports_infrared()) {
            return false;
        }
        let selected = imp.selected_frames.borrow();
        if selected.len() < 2 {
            return true;
        }
        let roll = imp.roll.borrow();
        let Some(roll) = roll.as_ref() else { return false };
        selected.iter().all(|i| {
            roll.frame(*i).is_some_and(|f| f.overrides.image_type.or(roll.settings.process.image_type).unwrap_or(nv_process::params::ImageType::ColourNegative).supports_infrared())
        })
    }

    fn ir_requested(&self) -> bool {
        self.imp().roll.borrow().as_ref().and_then(|r| r.settings.with_ir).unwrap_or_else(|| self.imp().with_ir.get())
    }

    /// The reserved frame, not the one being edited, determines the actual
    /// passes. Recheck for each frame of a batch, including manual advance.
    pub fn scan_with_ir(&self) -> bool {
        self.imp().device_ir.get()
            && self.ir_requested()
            && self.imp().scan_target.get().map_or_else(|| self.selection_allows_ir(), |i| self.effective_params(i).image_type.supports_infrared())
    }

    pub(super) fn warn_if_ir_skipped(&self) {
        if self.imp().device_ir.get() && self.ir_requested() && !self.scan_with_ir() {
            self.show_toast(tr("Scanning without infrared. Only colour negatives support infrared."));
        }
    }

    /// How the next final scan is made up of passes: the roll's choice, else the
    /// session's. Passes need memory for the sums, so very high resolutions scan once.
    pub fn scan_passes(&self) -> nv_acquire::passes::PassPlan {
        let imp = self.imp();
        let (samples, long) = {
            let roll = imp.roll.borrow();
            let s = roll.as_ref().and_then(|r| r.settings.samples).unwrap_or_else(|| imp.samples.get());
            let l = match roll.as_ref() {
                Some(r) => r.settings.long_exposure,
                None => imp.long_exposure.get(),
            };
            (s, l)
        };
        // Headless hooks for the hardware checks, like NV_AUTOSCAN.
        let samples = std::env::var("NV_SAMPLES").ok().and_then(|v| v.parse().ok()).unwrap_or(samples);
        let long = std::env::var("NV_LONG_EXPOSURE").ok().and_then(|v| v.parse().ok()).or(long);
        let plan =
            nv_acquire::passes::PassPlan { samples, long_exposure: long.filter(|_| imp.device_exposure.get()), max_offset: imp.prefs.borrow().pass_align_limit }.normalised();
        if self.scan_dpi() > MAX_PASSES_DPI {
            return nv_acquire::passes::PassPlan::SINGLE;
        }
        plan
    }

    /// The resolution of the quick preview: the preference, fitted to the scanner's steps.
    pub fn preview_dpi(&self) -> u32 {
        super::guided_ui::fit_dpi(&self.resolutions(), self.imp().prefs.borrow().preview_dpi)
    }

    /// The Samples and Multi-Exposure rows follow the roll and the scanner.
    pub(super) fn update_passes_rows(&self) {
        let imp = self.imp();
        let Some((samples, me, long)) = imp.passes_rows.borrow().clone() else { return };
        let plan = self.scan_passes();
        imp.updating_ui.set(true);
        let roll = imp.roll.borrow();
        samples.set_value(roll.as_ref().and_then(|r| r.settings.samples).unwrap_or_else(|| imp.samples.get()) as f64);
        let l = match roll.as_ref() {
            Some(r) => r.settings.long_exposure,
            None => imp.long_exposure.get(),
        };
        me.set_active(l.is_some());
        if let Some(l) = l {
            long.set_value(l as f64);
        }
        drop(roll);
        imp.updating_ui.set(false);
        me.set_visible(imp.device_exposure.get());
        long.set_visible(imp.device_exposure.get() && me.is_active());
        let too_big = self.scan_dpi() > MAX_PASSES_DPI;
        samples.set_sensitive(!too_big);
        me.set_sensitive(!too_big);
        samples.set_subtitle(&if too_big {
            tr_format!("Several passes are limited to {MAX_PASSES_DPI} dpi and below; this resolution scans once", MAX_PASSES_DPI = MAX_PASSES_DPI)
        } else if plan.total_scans() > 1 {
            tr_format!("{} scans of the frame in all, lined up and merged", plan.total_scans())
        } else {
            tr("Scans averaged to lower the noise (4 samples halve it); each is a full scan").to_owned()
        });
    }

    pub(super) fn resolutions(&self) -> Vec<u32> {
        let r = self.imp().device_resolutions.borrow().clone();
        if r.is_empty() { FALLBACK_DPI.to_vec() } else { r }
    }

    /// The inspector page: resolution, and what it costs in pixels and bytes.
    pub(super) fn build_scan_page(&self) -> gtk::ScrolledWindow {
        let page = adw::PreferencesPage::new();
        let group = adw::PreferencesGroup::builder().title(tr("Resolution")).description(tr("Used for the final scan. The preview is always quick and small.")).build();
        let row = adw::ComboRow::builder().title(tr("Scan Resolution")).build();
        let size = adw::ActionRow::builder().title(tr("File Size")).subtitle("").build();
        size.add_css_class("property");
        group.add(&row);
        let ir = adw::SwitchRow::builder().title(tr("Capture Infrared")).subtitle(infrared_description()).visible(false).build();
        group.add(&ir);
        let samples = adw::SpinRow::builder().title(tr("Samples")).adjustment(&gtk::Adjustment::new(1.0, 1.0, nv_acquire::passes::MAX_SAMPLES as f64, 1.0, 1.0, 0.0)).build();
        let me = adw::SwitchRow::builder().title(tr("Multi-Exposure")).subtitle(tr("Adds a longer exposure for cleaner shadows in dense film")).visible(false).build();
        let long = adw::SpinRow::builder()
            .title(tr("Long Exposure"))
            .subtitle(tr("Times the normal exposure"))
            .digits(1)
            .visible(false)
            .adjustment(&gtk::Adjustment::new(2.5, 1.5, 4.0, 0.1, 0.5, 0.0))
            .build();
        group.add(&samples);
        group.add(&me);
        group.add(&long);
        *self.imp().passes_rows.borrow_mut() = Some((samples.clone(), me.clone(), long.clone()));
        {
            let weak = self.downgrade();
            let apply = move || {
                let Some(win) = weak.upgrade() else { return };
                let imp = win.imp();
                if imp.updating_ui.get() {
                    return;
                }
                let Some((samples, me, long)) = imp.passes_rows.borrow().clone() else { return };
                let (s, l) = (samples.value() as u8, me.is_active().then(|| long.value() as f32));
                if let Some(roll) = imp.roll.borrow_mut().as_mut() {
                    roll.settings.samples = Some(s);
                    roll.settings.long_exposure = l;
                }
                imp.samples.set(s);
                imp.long_exposure.set(l);
                win.schedule_autosave();
                win.update_passes_rows();
                win.update_scan_size();
            };
            let a = apply.clone();
            samples.connect_value_notify(move |_| a());
            let a = apply.clone();
            me.connect_active_notify(move |_| a());
            long.connect_value_notify(move |_| apply());
        }
        group.add(&size);
        page.add(&group);
        *self.imp().ir_row.borrow_mut() = Some(ir.clone());
        let weak = self.downgrade();
        ir.connect_active_notify(move |r| {
            let Some(win) = weak.upgrade() else { return };
            if win.imp().updating_ui.get() {
                return;
            }
            if !win.selection_allows_ir() {
                if r.is_active() {
                    r.set_active(false);
                    win.show_toast(infrared_warning());
                }
                return;
            }
            let on = r.is_active();
            if let Some(roll) = win.imp().roll.borrow_mut().as_mut() {
                roll.settings.with_ir = Some(on);
            }
            win.imp().with_ir.set(on);
            win.schedule_autosave();
            win.update_scan_size();
        });
        *self.imp().scan_res_row.borrow_mut() = Some(row.clone());
        *self.imp().scan_size_row.borrow_mut() = Some(size);

        let weak = self.downgrade();
        row.connect_selected_notify(move |row| {
            let Some(win) = weak.upgrade() else { return };
            if win.imp().updating_ui.get() {
                return;
            }
            if let Some(dpi) = win.resolutions().get(row.selected() as usize).copied() {
                win.set_scan_dpi(dpi);
            }
        });
        self.fill_resolutions();

        gtk::ScrolledWindow::builder().hscrollbar_policy(gtk::PolicyType::Never).vexpand(true).child(&page).build()
    }

    /// Put the device's resolutions in the combo, keeping the chosen one selected.
    pub(super) fn fill_resolutions(&self) {
        let Some(row) = self.imp().scan_res_row.borrow().clone() else { return };
        let list = self.resolutions();
        let want = self.scan_dpi();
        self.imp().updating_ui.set(true);
        let labels: Vec<String> = list.iter().map(|d| dpi_label(*d)).collect();
        row.set_model(Some(&gtk::StringList::new(&labels.iter().map(String::as_str).collect::<Vec<_>>())));
        // The nearest offered step at or below the wish, else the first.
        let at = list.iter().rposition(|d| *d <= want).unwrap_or(0);
        row.set_selected(at as u32);
        self.imp().updating_ui.set(false);
        self.update_scan_size();
        self.refresh_advance_banner();
    }

    /// The roll (and the session) scans at `dpi` from now on.
    pub(super) fn set_scan_dpi(&self, dpi: u32) {
        self.imp().scan_dpi.set(dpi);
        if let Some(roll) = self.imp().roll.borrow_mut().as_mut() {
            roll.settings.resolution_dpi = Some(dpi);
        }
        self.schedule_autosave();
        self.update_scan_size();
        self.refresh_advance_banner();
    }

    /// "1714 × 1150 px, 11.3 MB at 16 bit" for the rectangle on the preview.
    pub(super) fn update_scan_size(&self) {
        self.update_passes_rows();
        let allowed = self.selection_allows_ir();
        let capture_ir = allowed && self.ir_requested();
        if let Some(r) = self.imp().ir_row.borrow().as_ref() {
            // Preserve the roll's preference for its colour negatives.
            let was_updating = self.imp().updating_ui.replace(true);
            r.set_active(capture_ir);
            self.imp().updating_ui.set(was_updating);
            r.set_sensitive(allowed);
            r.set_subtitle(if allowed { infrared_description() } else { infrared_warning() });
        }
        let Some(row) = self.imp().scan_size_row.borrow().clone() else { return };
        let Some(window) = self.imp().film_window_mm.get() else {
            row.set_subtitle(tr("Connect a scanner to see the size"));
            return;
        };
        let (w, h, bytes) = scan_size(window, self.frame_rect(), self.scan_dpi());
        if self.imp().device_ir.get() && capture_ir {
            // The infrared plane is one more sample per pixel.
            row.set_subtitle(&tr_format!("{w} × {h} px, {} as 16-bit colour and infrared", human_bytes(bytes / 3 * 4), w = w, h = h));
        } else {
            row.set_subtitle(&tr_format!("{w} × {h} px, {} as 16-bit colour", human_bytes(bytes), w = w, h = h));
        }
    }

    // ── Preferences ───────────────────────────────────────────────────────────

    pub(super) fn setup_preferences(&self) {
        *self.imp().prefs.borrow_mut() = Prefs::load();
        self.imp().prefs.borrow().appearance.apply();
        self.imp().scan_dpi.set(self.imp().prefs.borrow().scan_dpi);
        {
            let p = self.imp().prefs.borrow();
            self.imp().with_ir.set(p.scan_ir);
            self.imp().samples.set(p.samples);
            self.imp().long_exposure.set(p.long_exposure);
        }

        let action = gio::SimpleAction::new("preferences", None);
        let weak = self.downgrade();
        action.connect_activate(move |_, _| {
            if let Some(win) = weak.upgrade() {
                win.open_preferences();
            }
        });
        self.add_action(&action);
    }

    /// Put the preferred mark colour on the frame on screen and redraw it.
    pub(super) fn apply_mark_colour(&self) {
        let m = self.imp().prefs.borrow().mark_colour;
        let linear = [0, 1, 2].map(|c| nv_export::ColourSpace::Srgb.decode(m[c]));
        if let Some(p) = self.imp().proc_params.borrow_mut().as_mut() {
            p.dust.mark = linear;
        }
        self.refresh_canvas();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_size_follows_the_window_the_rectangle_and_the_resolution() {
        // The 8200i's window at 1200 ppi: 36.5 mm = 1724 px, 27.2 mm = 1285 px.
        let (w, h, bytes) = scan_size([36.5, 27.2], None, 1200);
        assert_eq!((w, h), (1724, 1285));
        assert_eq!(bytes, 1724 * 1285 * 6);
        // Half the width and height of the window: a quarter of the pixels.
        let (hw, hh, hb) = scan_size([36.5, 27.2], Some([0.0, 0.0, 0.5, 0.5]), 1200);
        assert_eq!((hw, hh), (862, 643));
        assert!((hb as f64 / bytes as f64 - 0.25).abs() < 0.01);
        // 7200 ppi is the 482 MB of DESIGN.md §1.
        let (_, _, big) = scan_size([36.5, 27.2], None, 7200);
        assert!((human_bytes(big)).starts_with("4"), "{}", human_bytes(big));
    }

    #[test]
    fn sizes_read_like_sizes() {
        assert_eq!(human_bytes(512 * 1024 - 1), "512 kB");
        assert_eq!(human_bytes(11_800_000), "11.3 MB");
        assert_eq!(human_bytes(482 * 1024 * 1024), "482 MB");
        assert_eq!(human_bytes(2048), "2 kB");
    }
}
