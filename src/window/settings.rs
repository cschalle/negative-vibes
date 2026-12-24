//! Which settings a frame renders with, and where an edit goes: the roll's
//! defaults ("Whole Roll") or the frame's own overrides ("This Frame").
//! Also per-frame undo history and roll analysis.

use crate::i18n::tr;
use adw::prelude::*;
use adw::subclass::prelude::ObjectSubclassIsExt;
use nv_film::builtin_profiles;
use nv_process::{FrameAnalysis, ProcessParams, Settings, analyse_frame, analysis_fields, default_params_for, roll_analysis};
use nv_store::RawReader;

use super::history::{History, Scope};
use super::{Window, imp};
use crate::canvas_geom as geom;

/// The look every roll starts from: generic colour negative, all defaults.
pub(super) fn base_params() -> ProcessParams {
    default_params_for(&builtin_profiles()[0])
}

impl Window {
    /// Defaults, then the roll's settings, then the frame's own.
    pub(super) fn effective_params(&self, idx: u32) -> ProcessParams {
        let mut p = base_params();
        if let Some(roll) = self.imp().roll.borrow().as_ref() {
            roll.settings.process.apply_to(&mut p);
            if let Some(f) = roll.frame(idx) {
                f.overrides.apply_to(&mut p);
            }
        }
        // How marks are painted is a preference, not part of a frame's look.
        p.dust.align_limit = self.imp().prefs.borrow().ir_align_limit;
        let m = self.imp().prefs.borrow().mark_colour;
        p.dust.mark = [0, 1, 2].map(|c| nv_export::ColourSpace::Srgb.decode(m[c]));
        p
    }

    /// The frame's rectangle on the image on screen, as fractions, when that
    /// image is a preview that holds it.
    fn frame_region(&self, idx: u32) -> Option<[f32; 4]> {
        if !self.imp().preview_ready.get() {
            return None;
        }
        let (w, h) = self.scan_image_size()?;
        let crop = self.imp().roll.borrow().as_ref()?.frame(idx)?.geometry.crop?;
        let r = geom::crop_to_rect(crop, w as u32, h as u32)?;
        Some([r[0] as f32, r[1] as f32, r[2] as f32, r[3] as f32])
    }

    /// Make the frame on screen render with its own settings: sets the
    /// parameters, the inspector, and the undo history that belongs to it,
    /// then renders. `None` is an image with no frame (a loose file).
    pub(super) fn load_params_for(&self, idx: Option<u32>) {
        let imp = self.imp();
        let known = idx.filter(|i| imp.roll.borrow().as_ref().is_some_and(|r| r.frame(*i).is_some()));
        let mut params = match known {
            Some(i) => self.effective_params(i),
            None => imp.proc_params.borrow().clone().unwrap_or_else(base_params),
        };
        params.conversion.region = known.and_then(|i| self.frame_region(i));
        // What the scan was sampled at is a property of the scan, not of the
        // look: it is not stored with the parameters and is not carried by a
        // look copied from another frame, so it has to be stamped on here,
        // every time a frame's parameters are put together. Leaving it to the
        // inspector's own read-back is not enough -- that only runs when
        // someone moves a control, so until they did, the stage sat switched
        // on and doing nothing.
        params.deconv.px_per_mm = self.scan_px_per_mm();

        // No film base from the roll or the frame: read it off the rebate.
        // (Not stored: it follows the picture until someone sets one.)
        if (known.is_none() || params.conversion.film_base.is_none())
            && let Some(proxy) = imp.proxy.borrow().as_ref()
        {
            params.conversion.film_base = Some(nv_process::estimate_film_base_proxy(proxy));
        }

        // Undo history is per frame: put the old one away, take this one's.
        {
            let mut all = imp.histories.borrow_mut();
            let previous = std::mem::take(&mut *imp.history.borrow_mut());
            if !previous.is_empty() {
                all.insert(imp.history_key.get(), previous);
            }
            let key = known.unwrap_or(0);
            let mut h = all.remove(&key).unwrap_or_default();
            if h.is_empty() {
                h = History::new(params.clone(), imp.scope.get());
            } else {
                // The roll may have changed under this frame since it was last shown.
                h.ensure_current(&params, Scope::Frame);
            }
            *imp.history.borrow_mut() = h;
            imp.history_key.set(key);
        }

        self.sync_widgets(&params);
        *imp.proc_params.borrow_mut() = Some(params);
        // Both read the film type from proc_params, so they follow its assignment.
        self.update_dust_availability();
        self.update_scan_size();
        imp.film_base_ready.set(true);
        self.refresh_canvas();
    }

    /// Dust removal needs an infrared plane: say so when the scan on the
    /// canvas has none, and do not offer controls that would do nothing.
    pub(super) fn update_dust_availability(&self) {
        let imp = self.imp();
        let has_ir = imp.proxy.borrow().as_ref().is_some_and(|p| p.ir.is_some());
        let software = imp.dust_method_row.borrow().as_ref().is_some_and(|r| r.selected() == 1);
        // Software detection works on any scan; infrared needs the plane.
        let kodachrome = imp.proc_params.borrow().as_ref().is_some_and(|p| p.image_type == nv_process::params::ImageType::Kodachrome);
        // Kodachrome's dyes block infrared, so the plane cannot show its dust.
        let usable = (has_ir && !kodachrome) || software;
        for r in [
            imp.dust_mode_row.borrow().as_ref().map(|r| r.upcast_ref::<gtk::Widget>().clone()),
            imp.dust_detection_row.borrow().as_ref().map(|r| r.upcast_ref::<gtk::Widget>().clone()),
        ]
        .into_iter()
        .flatten()
        {
            r.set_sensitive(usable);
        }
        if let Some(n) = imp.dust_note_row.borrow().as_ref() {
            n.set_subtitle(if kodachrome { tr("Kodachrome blocks infrared like the picture, so use the software method") } else { tr("This scan has no infrared plane") });
            n.set_visible((!has_ir || kodachrome) && !software);
        }
        if let Some(d) = imp.dust_defect_row.borrow().as_ref() {
            d.set_visible(software);
        }
    }

    /// The frame's rectangle moved: measurements follow it.
    pub(super) fn refresh_region(&self) {
        let Some(idx) = *self.imp().selected_frame.borrow() else { return };
        let region = self.frame_region(idx);
        let changed = match self.imp().proc_params.borrow_mut().as_mut() {
            Some(p) if p.conversion.region != region => {
                p.conversion.region = region;
                true
            }
            _ => false,
        };
        if changed {
            self.refresh_canvas();
        }
    }

    /// Record an edit from `old` to `new` where the scope says: the roll's
    /// defaults, or this frame's overrides.
    pub(super) fn record_edit(&self, old: &ProcessParams, new: &ProcessParams) {
        self.record_edit_in(old, new, self.imp().scope.get());
    }

    /// [`record_edit`](Self::record_edit) in a given scope: an undo goes back
    /// to where the edit it undoes was made.
    pub(super) fn record_edit_in(&self, old: &ProcessParams, new: &ProcessParams, scope: Scope) {
        let mut diff = Settings::diff(old, new);
        // Brush strokes are marks on one frame's picture: whatever the scope,
        // they are that frame's own and never the roll's.
        let strokes = diff.take_strokes();
        let Some(idx) = *self.imp().selected_frame.borrow() else { return };
        if diff.is_empty() && strokes.is_empty() {
            return;
        }
        let edited = if scope == Scope::Roll { self.all_frame_indices() } else { self.selected_indices() };
        self.imp().dirty_thumbs.borrow_mut().extend(edited);
        self.remember_group();
        if let Some(roll) = self.imp().roll.borrow_mut().as_mut() {
            if !strokes.is_empty()
                && let Some(f) = roll.frame_mut(idx)
            {
                f.overrides.merge(&strokes);
            }
            if !diff.is_empty() {
                match scope {
                    Scope::Roll => {
                        roll.settings.process.merge(&diff);
                        // This frame follows the roll now, for what it just set.
                        if let Some(f) = roll.frame_mut(idx) {
                            f.overrides.clear(&diff);
                        }
                    }
                    Scope::Frame => {
                        for i in self.selected_indices() {
                            if let Some(f) = roll.frame_mut(i) {
                                f.overrides.merge(&diff);
                            }
                        }
                    }
                }
            }
        }
        self.schedule_autosave();
    }

    pub(super) fn set_scope(&self, scope: imp::Scope) {
        self.imp().scope.set(scope);
    }

    // ── Roll analysis ─────────────────────────────────────────────────────────

    /// Measure every frame and fix the median as the roll's conversion.
    pub(super) fn analyse_roll(&self) {
        let imp = self.imp();
        if imp.busy.get() || imp.analysing.get() {
            return;
        }
        let jobs: Vec<(u32, std::path::PathBuf, bool, Option<[u32; 4]>, ProcessParams)> = {
            let roll = imp.roll.borrow();
            let Some(roll) = roll.as_ref() else {
                self.show_toast(tr("Open a roll first"));
                return;
            };
            roll.frames
                .iter()
                .filter_map(|f| {
                    let src = self.frame_source(f.index)?;
                    Some((f.index, src.path, src.is_preview, src.crop, self.effective_params(f.index)))
                })
                .collect()
        };
        if jobs.is_empty() {
            self.show_toast(tr("No previewed frames to analyse"));
            return;
        }

        imp.analysing.set(true);
        self.show_toast(&match jobs.len() {
            1 | 2 => tr_format!("Analysing {} frame… three or more give a steadier result", jobs.len()),
            n => tr_format!("Analysing {n} frames…", n = n),
        });
        let weak = self.downgrade();
        glib::MainContext::default().spawn_local(async move {
            let mut results: Vec<FrameAnalysis> = Vec::new();
            for (_, path, is_preview, crop, params) in jobs {
                let one = gio::spawn_blocking(move || {
                    let buf = RawReader::read(&path).ok()?;
                    let region = crop
                        .filter(|_| is_preview)
                        .and_then(|c| geom::crop_to_rect(c, buf.width, buf.effective_height()))
                        .map(|r| [r[0] as f32, r[1] as f32, r[2] as f32, r[3] as f32]);
                    let proxy = nv_process::Proxy::from_raw(&buf, nv_process::DEFAULT_PROXY_PIXELS);
                    analyse_frame(&proxy, region, &params)
                })
                .await;
                if let Ok(Some(a)) = one {
                    results.push(a);
                }
            }
            let Some(win) = weak.upgrade() else { return };
            win.imp().analysing.set(false);
            let Some(roll_wide) = roll_analysis(&results) else {
                win.show_toast(tr("Could not analyse the roll"));
                return;
            };
            win.set_roll_analysis(Some(roll_wide.settings()));
            win.show_toast(&tr_format!("Roll analysed from {} frames", results.len()));
        });
    }

    /// Set (or, with `None`, clear) the roll-wide conversion that analysis fixes.
    pub(super) fn set_roll_analysis(&self, fixed: Option<Settings>) {
        if let Some(roll) = self.imp().roll.borrow_mut().as_mut() {
            match &fixed {
                Some(s) => roll.settings.process.merge(s),
                None => roll.settings.process.clear(&analysis_fields()),
            }
            // Frames follow the roll's conversion, not a stale one of their own.
            for f in &mut roll.frames {
                f.overrides.clear(&analysis_fields());
            }
        }
        let sel = *self.imp().selected_frame.borrow();
        if sel.is_some() && self.imp().proxy.borrow().is_some() {
            self.load_params_for(sel);
        }
        self.schedule_autosave();
    }
}
