//! The roll's frames: the sidebar list, selection, previews on disk,
//! detection, delete/duplicate/keep, importing raw scans, and auto-save.

use crate::i18n::tr;
use std::path::PathBuf;

use adw::prelude::*;
use adw::subclass::prelude::ObjectSubclassIsExt;
use gtk::gdk;
use nv_store::{Frame, FrameState, RawReader, RawWriter, Roll, RollStore};

use super::{Window, imp};
use crate::canvas_geom as geom;

/// Longest side of a sidebar thumbnail, in pixels.
const THUMB_SIDE: u32 = 96;
/// Auto-save delay after the last edit (DESIGN.md §6.4).
const AUTOSAVE_SECS: u32 = 2;

/// Where a frame's image comes from: the file, whether it is the preview
/// (as opposed to a full scan), and the frame's crop within a preview.
/// What loading a frame produced.
enum Loaded {
    Whole(nv_image::FrameBuf, nv_process::Proxy),
    Proxy(nv_process::Proxy, (u32, u32)),
}

pub(super) struct Source {
    pub path: PathBuf,
    pub is_preview: bool,
    pub crop: Option<[u32; 4]>,
    pub orientation: nv_process::Orientation,
    pub angle: f32,
}

fn now_iso() -> String {
    glib::DateTime::now_utc().ok().and_then(|d| d.format_iso8601().ok()).map(|s| s.to_string()).unwrap_or_default()
}

impl Window {
    // ── Auto-save ─────────────────────────────────────────────────────────────

    /// Save `roll.json` two seconds after the last edit.
    pub(super) fn schedule_autosave(&self) {
        if let Some(id) = self.imp().autosave_id.take() {
            id.remove();
        }
        let weak = self.downgrade();
        let id = glib::timeout_add_seconds_local_once(AUTOSAVE_SECS, move || {
            if let Some(win) = weak.upgrade() {
                // The source is gone once it has fired; drop the handle
                // without removing it.
                let _ = win.imp().autosave_id.take();
                win.save_roll();
                win.refresh_thumbnails_after_edit();
            }
        });
        *self.imp().autosave_id.borrow_mut() = Some(id);
    }

    // A user may select a different row before the debounce timer fires.
    fn refresh_thumbnails_after_edit(&self) {
        let pending = self.imp().dirty_thumbs.take();
        if !pending.is_empty() {
            self.spawn_thumbnails(pending.into_iter().collect());
        }
    }

    /// Write any pending change now (on close, before a long scan).
    pub(super) fn flush_autosave(&self) {
        if let Some(id) = self.imp().autosave_id.take() {
            id.remove();
            self.save_roll();
            self.refresh_thumbnails_after_edit();
        }
    }

    // ── Lookups ───────────────────────────────────────────────────────────────

    pub(super) fn raw_file(&self, name: &str) -> Option<PathBuf> {
        if std::path::Path::new(name).file_name()?.to_str()? != name {
            return None;
        }
        let root = self.imp().roll_root.borrow().clone()?;
        Some(root.join("raw").join(name))
    }

    pub(super) fn frame_source(&self, idx: u32) -> Option<Source> {
        let roll = self.imp().roll.borrow();
        let frame = roll.as_ref()?.frame(idx)?;
        let orient = nv_process::Orientation { rotation: frame.geometry.rotation % 4, flip_h: frame.geometry.flip_h, flip_v: frame.geometry.flip_v };
        let preview = frame
            .preview
            .as_ref()
            .and_then(|p| Some(Source { path: self.raw_file(p)?, is_preview: true, crop: frame.geometry.crop, orientation: orient, angle: frame.geometry.angle }));
        // A scanned frame shows its scan (the preview is for framing); the person can ask
        // for the preview instead, to frame it again.
        let scan = frame.raw.as_ref().and_then(|r| self.raw_file(&r.filename)).filter(|p| p.exists()).map(|path| Source {
            path,
            is_preview: false,
            crop: None,
            orientation: orient,
            angle: frame.geometry.angle,
        });
        if self.imp().preview_view.borrow().contains(&idx) && preview.is_some() { preview } else { scan.or(preview) }
    }

    pub(super) fn frame_index_at(&self, position: usize) -> Option<u32> {
        self.imp().roll.borrow().as_ref()?.frames.get(position).map(|f| f.index)
    }

    pub(super) fn selected(&self) -> Option<u32> {
        *self.imp().selected_frame.borrow()
    }

    /// Whether a scanner is attached and open.
    pub(super) fn device_ready(&self) -> bool {
        matches!(*self.imp().scan_state.borrow(), imp::ScanUiState::Ready { .. })
    }

    // ── Busy state ────────────────────────────────────────────────────────────

    /// Only acquisition controls are busy. The editor owns a different
    /// buffer and remains usable throughout the scan and the disk write.
    pub(super) fn set_busy(&self, busy: bool) {
        self.imp().busy.set(busy);
        // Only the scan target changed. Leave the focused editor and
        // controls in all the other rows in place, including on cancel.
        let target = if busy { self.imp().scan_target.get() } else { self.imp().scan_target.take() };
        if let Some(idx) = target {
            self.refresh_frame_row(idx);
        }
        if busy {
            self.set_scan_controls_sensitive(false, false);
        } else {
            self.update_scan_controls();
        }
        // While the scanner works, Preview is Stop (DESIGN.md §8.3). An import
        // is busy too, but has nothing to stop.
        if let Some(b) = self.imp().preview_btn.borrow().as_ref() {
            if !busy {
                self.imp().acquiring.set(false);
            }
            let scanning = busy && self.imp().acquiring.get();
            b.set_label(if scanning { tr("Stop") } else { tr("Preview") });
            if scanning {
                b.set_sensitive(true);
            }
        }
    }

    /// With the holder at the next frame, Scan gets its own fresh preview.
    pub(super) fn update_scan_controls(&self) {
        if self.imp().busy.get() {
            return;
        }
        let ready = self.device_ready();
        self.set_scan_controls_sensitive(ready, ready && (self.imp().preview_ready.get() || self.advancing()));
    }

    // ── Selection and loading ─────────────────────────────────────────────────

    /// Show a frame: select its row and load its image.
    pub(super) fn select_frame(&self, idx: u32) {
        self.select_only(Some(idx));
        self.sync_list_selection();
        self.load_selected_frame(idx);
    }

    pub(super) fn load_selected_frame(&self, idx: u32) {
        self.imp().live_old.take();
        self.imp().stroke_points.borrow_mut().clear();
        let Some(src) = self.frame_source(idx) else {
            self.clear_canvas();
            self.load_params_for(Some(idx));
            self.set_page(if self.imp().scan_target.get() == Some(idx) {
                "canvas"
            } else if self.device_ready() {
                "insert-film"
            } else {
                "no-scanner"
            });
            return;
        };

        // Frames cut from one preview share its file: only the rectangle moves.
        let already = self.imp().displayed_file.borrow().as_deref() == Some(src.path.as_path()) && self.has_image();
        if already {
            self.show_frame_rect(&src);
            self.load_params_for(Some(idx));
            return;
        }

        self.clear_canvas();
        self.set_page("canvas");
        if let Some(loading) = self.imp().loading_picture.borrow().as_ref() {
            loading.start();
        }
        let generation = self.imp().load_gen.get();
        let weak = self.downgrade();
        glib::MainContext::default().spawn_local(async move {
            let (path, is_preview) = (src.path.clone(), src.is_preview);
            // A preview is small and is edited and saved from memory. A scan
            // can be 482 MB: only its working-size copy is made, a strip at a
            // time, and the frame itself is read again only to export it.
            let result = gio::spawn_blocking(move || {
                if is_preview {
                    RawReader::read(&path)
                        .map(|buf| {
                            let proxy = nv_process::Proxy::from_raw(&buf, nv_process::DEFAULT_PROXY_PIXELS);
                            Loaded::Whole(buf, proxy)
                        })
                        .map_err(|e| e.to_string())
                } else {
                    RawReader::proxy(&path, nv_process::DEFAULT_PROXY_PIXELS).map(|(p, size)| Loaded::Proxy(p, size)).map_err(|e| e.to_string())
                }
            })
            .await;
            let Some(win) = weak.upgrade() else { return };
            if win.imp().load_gen.get() != generation {
                return; // another frame was picked meanwhile
            }
            if !matches!(&result, Ok(Ok(_)))
                && let Some(loading) = win.imp().loading_picture.borrow().as_ref()
            {
                loading.stop();
            }
            match result {
                Ok(Ok(loaded)) => {
                    // Set before loading: the frame's measuring region depends on them.
                    *win.imp().displayed_file.borrow_mut() = Some(src.path.clone());
                    win.imp().preview_ready.set(src.is_preview);
                    match loaded {
                        Loaded::Whole(buf, proxy) => win.load_frame_buf_with_proxy(buf, proxy),
                        Loaded::Proxy(proxy, size) => win.load_proxy_only(proxy, size),
                    }
                    win.show_frame_rect(&src);
                }
                Ok(Err(e)) => win.show_toast(&tr_format!("Could not load frame {idx}: {e}", idx = idx, e = e)),
                Err(_) => win.show_toast(&tr_format!("Could not load frame {idx}", idx = idx)),
            }
        });
    }

    /// Put the frame's rectangle on the canvas and set the buttons for it.
    fn show_frame_rect(&self, src: &Source) {
        let rect = src.crop.filter(|_| src.is_preview).and_then(|c| {
            let (w, h) = self.scan_image_size()?;
            geom::crop_to_rect(c, w as u32, h as u32)
        });
        self.imp().frame_rect.set(rect);
        if let Some(a) = self.imp().frame_overlay.borrow().as_ref() {
            a.queue_draw();
        }
        self.imp().preview_ready.set(src.is_preview);
        self.update_scan_controls();
        self.update_info_label();
    }

    pub(super) fn clear_canvas(&self) {
        let imp = self.imp();
        imp.load_gen.set(imp.load_gen.get().wrapping_add(1));
        if let Some(loading) = imp.loading_picture.borrow().as_ref() {
            loading.stop();
        }
        imp.last_rgb.take();
        imp.hq_gen.set(imp.hq_gen.get().wrapping_add(1));
        imp.loupe_gen.set(imp.loupe_gen.get().wrapping_add(1));
        imp.aperture.set(None);
        imp.film_base_ready.set(false);
        imp.loupe_frozen.borrow_mut().take();
        imp.loupe_pointer.set(None);
        if let Some(pic) = imp.hq_picture.borrow().as_ref() {
            pic.set_paintable(None::<&gdk::Paintable>);
        }
        if let Some(pic) = imp.loupe_picture.borrow().as_ref() {
            pic.set_paintable(None::<&gdk::Paintable>);
        }
        *imp.scan_buf.borrow_mut() = None;
        imp.scan_dims.set(None);
        *imp.proxy.borrow_mut() = None;
        *imp.histogram.borrow_mut() = None;
        *imp.levels.borrow_mut() = None;
        if let Some(a) = imp.histogram_area.borrow().as_ref() {
            a.queue_draw();
        }
        *imp.displayed_file.borrow_mut() = None;
        imp.frame_rect.set(None);
        imp.preview_ready.set(false);
        if let Some(pic) = imp.canvas_picture.borrow().as_ref() {
            pic.set_paintable(None::<&gdk::Paintable>);
        }
        if let Some(a) = imp.frame_overlay.borrow().as_ref() {
            a.queue_draw();
        }
        self.update_scan_controls();
        self.update_info_label();
    }

    /// "1200 ppi · 1555 × 1090 px" under the canvas.
    pub(super) fn update_info_label(&self) {
        let imp = self.imp();
        let Some(label) = imp.info_label.borrow().clone() else { return };
        let text = match self.canvas_image_size() {
            None => String::new(),
            Some((w, h)) => {
                let dpi = self.selected().and_then(|i| imp.roll.borrow().as_ref()?.frame(i)?.raw.as_ref().map(|r| r.scan.resolution_dpi)).filter(|d| *d > 0);
                match dpi {
                    Some(d) if !imp.preview_ready.get() => tr_format!("{d} ppi · {w:.0} × {h:.0} px", d = d, w = w, h = h),
                    _ => format!("{w:.0} × {h:.0} px"),
                }
            }
        };
        label.set_text(&text);
    }

    pub(super) fn select_relative(&self, step: isize) {
        let roll_ref = self.imp().roll.borrow();
        let Some(roll) = roll_ref.as_ref() else { return };
        let cur = self.selected().and_then(|i| roll.frames.iter().position(|f| f.index == i));
        let next = match cur {
            Some(p) => p as isize + step,
            None => 0,
        };
        if let Some(idx) = usize::try_from(next).ok().and_then(|p| roll.frames.get(p)).map(|f| f.index) {
            drop(roll_ref);
            self.select_frame(idx);
        }
    }

    // ── The list ──────────────────────────────────────────────────────────────

    fn update_frame_row(&self, row: &gtk::ListBoxRow, frame: &Frame) {
        let (idx, weak) = (frame.index, self.downgrade());
        let on_toggle = move |negative: bool| {
            let Some(win) = weak.upgrade() else { return };
            if negative {
                win.imp().thumb_negative.borrow_mut().insert(idx);
            } else {
                win.imp().thumb_negative.borrow_mut().remove(&idx);
            }
            win.spawn_thumbnails(vec![idx]);
        };
        let imp = self.imp();
        let negative = imp.thumb_negative.borrow().contains(&idx);
        let pictures = fill_frame_row(row, frame, imp.thumbs.borrow().get(&idx), negative, imp.scan_target.get() == Some(idx), on_toggle);
        imp.thumb_widgets.borrow_mut().insert(idx, pictures);
    }

    pub(super) fn refresh_frame_row(&self, idx: u32) {
        let Some(list) = self.imp().frame_list.borrow().clone() else { return };
        let roll = self.imp().roll.borrow();
        let Some(roll) = roll.as_ref() else { return };
        if let Some((pos, frame)) = roll.frames.iter().enumerate().find(|(_, f)| f.index == idx)
            && let Some(row) = list.row_at_index(pos as i32)
        {
            self.update_frame_row(&row, frame);
        }
    }

    pub(super) fn rebuild_frame_list(&self) {
        let Some(list) = self.imp().frame_list.borrow().clone() else { return };
        self.imp().suppress_select.set(true);
        self.imp().thumb_widgets.borrow_mut().clear();
        let mut pos = 0;
        if let Some(roll) = self.imp().roll.borrow().as_ref() {
            for frame in &roll.frames {
                let row = list.row_at_index(pos).unwrap_or_else(|| {
                    let row = gtk::ListBoxRow::new();
                    list.append(&row);
                    row
                });
                self.update_frame_row(&row, frame);
                pos += 1;
            }
        }
        while let Some(row) = list.row_at_index(pos) {
            list.remove(&row);
        }
        self.imp().suppress_select.set(false);
        self.sync_list_selection();
    }

    /// Frame actions are shared by the toolbar, keyboard and context menu.
    pub(super) fn setup_frames(&self) {
        let actions: [(&str, fn(&Window)); 11] = [
            ("select-all-frames", |w| {
                if let Some(list) = w.imp().frame_list.borrow().as_ref() {
                    list.select_all();
                }
            }),
            ("rename-frame", |w| w.rename_frame()),
            ("toggle-view", |w| w.toggle_preview_view()),
            ("detect-frames", |w| w.detect_frames()),
            ("delete-frame", |w| w.confirm_delete_frames()),
            ("duplicate-frame", |w| w.duplicate_frame()),
            ("toggle-keep", |w| w.toggle_rating(1)),
            ("toggle-reject", |w| w.toggle_rating(-1)),
            ("next-frame", |w| w.select_relative(1)),
            ("prev-frame", |w| w.select_relative(-1)),
            ("advance-holder", |w| w.show_advance_banner()),
        ];
        for (name, f) in actions {
            let action = gio::SimpleAction::new(name, None);
            let weak = self.downgrade();
            action.connect_activate(move |_, _| {
                if let Some(win) = weak.upgrade()
                    && (!win.imp().busy.get() || !matches!(name, "detect-frames" | "advance-holder"))
                {
                    f(&win);
                }
            });
            self.add_action(&action);
        }
    }

    /// Swap the frame on screen between its scan and the preview it was framed on.
    fn toggle_preview_view(&self) {
        let Some(idx) = self.selected() else { return };
        let (has_scan, has_preview) = self.imp().roll.borrow().as_ref().and_then(|r| r.frame(idx)).map_or((false, false), |f| (f.raw.is_some(), f.preview.is_some()));
        if !(has_scan && has_preview) {
            self.show_toast(if has_scan { tr("This frame has no preview") } else { tr("This frame has not been scanned") });
            return;
        }
        {
            let mut set = self.imp().preview_view.borrow_mut();
            if !set.remove(&idx) {
                set.insert(idx);
            }
        }
        self.select_frame(idx);
    }

    // ── Thumbnails ────────────────────────────────────────────────────────────

    /// Build sidebar thumbnails in the background, one frame at a time. A thumbnail is the
    /// positive, through the frame's own film settings, unless the frame is set to show its
    /// negative.
    pub(super) fn spawn_thumbnails(&self, indices: Vec<u32>) {
        let jobs: Vec<_> = {
            let mut versions = self.imp().thumb_version.borrow_mut();
            indices
                .into_iter()
                .map(|idx| {
                    let v = versions.entry(idx).or_default();
                    *v = v.wrapping_add(1);
                    (idx, *v)
                })
                .collect()
        };
        let root = self.imp().roll_root.borrow().clone();
        let weak = self.downgrade();
        glib::MainContext::default().spawn_local(async move {
            for (idx, version) in jobs {
                let Some(win) = weak.upgrade() else { return };
                if *win.imp().roll_root.borrow() != root {
                    return;
                }
                if win.imp().thumb_version.borrow().get(&idx) != Some(&version) {
                    continue;
                }
                let Some(src) = win.frame_source(idx) else { continue };
                let Some(id) = win.frame_id(idx) else { continue };
                let negative = win.imp().thumb_negative.borrow().contains(&idx);
                let params = win.effective_params(idx);
                drop(win);
                let thumb = gio::spawn_blocking(move || {
                    let (w, h, px) = if !negative {
                        positive_thumbnail(&src, params)?
                    } else if src.is_preview {
                        let buf = RawReader::read(&src.path).ok()?;
                        let region = src.crop.and_then(|c| geom::crop_to_rect(c, buf.width, buf.effective_height()));
                        buf.thumbnail_rgba(THUMB_SIDE, region)
                    } else {
                        // A big scan: its working-size copy, streamed, is plenty for a thumbnail.
                        let (proxy, _) = RawReader::proxy(&src.path, 1 << 18).ok()?;
                        proxy.thumbnail_rgba(THUMB_SIDE)
                    };
                    let (w, h, px) = src.orientation.apply(&px, w as usize, h as usize, 4);
                    let px = nv_process::straighten::straighten_u8(&px, w, h, 4, src.angle);
                    Some((w as u32, h as u32, px))
                })
                .await;
                let Some(win) = weak.upgrade() else { return };
                if let Ok(Some((w, h, px))) = thumb
                    && *win.imp().roll_root.borrow() == root
                    && win.frame_id(idx).as_ref() == Some(&id)
                    && win.imp().thumb_version.borrow().get(&idx) == Some(&version)
                    && win.imp().thumb_negative.borrow().contains(&idx) == negative
                    && w > 0
                    && h > 0
                {
                    let texture = gdk::MemoryTexture::new(w as i32, h as i32, gdk::MemoryFormat::R8g8b8a8, &glib::Bytes::from_owned(px), (w * 4) as usize);
                    if let Some((picture, placeholder)) = win.imp().thumb_widgets.borrow().get(&idx) {
                        picture.set_paintable(Some(&texture));
                        placeholder.set_opacity(0.0);
                    }
                    win.imp().thumbs.borrow_mut().insert(idx, texture.upcast());
                }
            }
        });
    }

    pub(super) fn all_frame_indices(&self) -> Vec<u32> {
        self.imp().roll.borrow().as_ref().map(|r| r.frames.iter().map(|f| f.index).collect()).unwrap_or_default()
    }

    // ── Previews ──────────────────────────────────────────────────────────────

    pub(super) fn frame_id(&self, idx: u32) -> Option<String> {
        self.imp().roll.borrow().as_ref()?.frame(idx).map(|f| f.id.clone())
    }

    /// A preview can be shared by several cuts. A new capture for one
    /// must never replace a file another frame still uses.
    pub(super) fn capture_path(&self, usual: PathBuf, idx: u32) -> PathBuf {
        if !usual.exists() {
            return usual;
        }
        let Some(name) = usual.file_name().and_then(|n| n.to_str()) else { return usual };
        let shared = self
            .imp()
            .roll
            .borrow()
            .as_ref()
            .is_some_and(|r| r.frames.iter().any(|f| f.index != idx && (f.preview.as_deref() == Some(name) || f.raw.as_ref().is_some_and(|raw| raw.filename == name))));
        if shared { usual.with_file_name(format!("{}-{name}", glib::uuid_string_random())) } else { usual }
    }

    /// Persist the reserved preview before unlocking roll changes. The
    /// selected frame and canvas may change at any point in this function.
    pub(super) fn adopt_preview(&self) {
        let imp = self.imp();
        let (Some(idx), Some(root), Some(buf)) = (imp.scan_target.get(), imp.roll_root.borrow().clone(), imp.incoming_buf.take()) else {
            self.end_batch();
            self.abort_acquisition();
            return;
        };
        let size = [buf.width, buf.effective_height()];
        let path = self.capture_path(RollStore::from_parts(root, Roll::new("")).preview_path(idx), idx);
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let weak = self.downgrade();
        glib::MainContext::default().spawn_local(async move {
            let write_path = path.clone();
            let result = gio::spawn_blocking(move || {
                RawWriter::write_scan(&buf, &write_path)?;
                let proxy = nv_process::Proxy::from_raw(&buf, nv_process::DEFAULT_PROXY_PIXELS);
                Ok::<_, nv_store::StoreError>((buf, proxy))
            })
            .await;
            let Some(win) = weak.upgrade() else { return };
            let (buf, proxy) = match result {
                Ok(Ok(pair)) => pair,
                failure => {
                    let msg = match failure {
                        Ok(Err(e)) => e.to_string(),
                        _ => tr("The writer stopped unexpectedly.").to_owned(),
                    };
                    win.end_batch();
                    win.abort_acquisition();
                    win.show_error(tr("The preview could not be saved"), &msg);
                    return;
                }
            };
            if let Some(f) = win.imp().roll.borrow_mut().as_mut().and_then(|r| r.frame_mut(idx)) {
                if f.preview_size != Some(size) {
                    f.geometry.crop = None;
                }
                f.preview = Some(name);
                f.preview_size = Some(size);
                f.preview_dpi = Some(win.imp().acquisition_dpi.get());
                f.state = FrameState::Previewed;
            }
            if win.selected() == Some(idx) {
                win.clear_canvas();
                win.imp().displayed_file.replace(Some(path));
                win.imp().preview_ready.set(true);
                win.load_frame_buf_with_proxy(buf, proxy);
                if let Some(src) = win.frame_source(idx) {
                    win.show_frame_rect(&src);
                }
            }
            win.set_busy(false);
            win.spawn_thumbnails(vec![idx]);
            if win.save_roll().is_some() {
                win.on_scan_done(idx);
            } else {
                win.end_batch();
            }
        });
    }

    // ── Detect, delete, duplicate, rate ───────────────────────────────────────

    /// Find the frames on the preview and make one roll frame for each.
    pub(super) fn detect_frames(&self) {
        let imp = self.imp();
        let Some(idx) = self.selected() else {
            self.show_toast(tr("Preview the film first"));
            return;
        };
        let preview = imp.roll.borrow().as_ref().and_then(|r| r.frame(idx)?.preview.clone());
        let showing_it = preview.as_ref().and_then(|p| self.raw_file(p)).is_some_and(|p| imp.displayed_file.borrow().as_deref() == Some(p.as_path()));
        let (Some(preview), true, Some((iw, ih))) = (preview, showing_it, self.scan_image_size()) else {
            self.show_toast(tr("Preview the film first"));
            return;
        };

        // Detection needs little resolution.
        let rects = {
            let buf = imp.scan_buf.borrow();
            let Some(buf) = buf.as_ref() else { return };
            let (w, h, rgba) = buf.thumbnail_rgba(1024, None);
            let luma: Vec<u8> = rgba.as_chunks::<4>().0.iter().map(|p| ((p[0] as u16 + p[1] as u16 + p[2] as u16) / 3) as u8).collect();
            nv_film::detect_frames(&luma, w as usize, h as usize, nv_film::DetectOptions::default())
        };
        let crop_of = |r: [f64; 4]| geom::rect_to_crop(r, iw as u32, ih as u32);

        let mut fresh = Vec::new();
        if let Some(roll) = imp.roll.borrow_mut().as_mut() {
            let preview_dpi = roll.frame(idx).and_then(|f| f.preview_dpi);
            // Redoing detection replaces earlier unscanned cuts of this preview.
            roll.frames.retain(|f| f.index == idx || f.preview.as_deref() != Some(&preview) || f.raw.is_some());
            if let Some(f) = roll.frame_mut(idx) {
                f.geometry.crop = Some(crop_of(rects[0]));
            }
            let mut pos = roll.frames.iter().position(|f| f.index == idx).unwrap_or(0);
            for r in &rects[1..] {
                let next = roll.frames.iter().map(|f| f.index).max().unwrap_or(0) + 1;
                let mut f = Frame::new(next);
                f.preview = Some(preview.clone());
                f.preview_size = Some([iw as u32, ih as u32]);
                f.preview_dpi = preview_dpi;
                f.state = FrameState::Previewed;
                f.geometry.crop = Some(crop_of(*r));
                pos += 1;
                roll.frames.insert(pos, f);
                fresh.push(next);
            }
        }

        imp.frame_rect.set(Some(rects[0]));
        if let Some(a) = imp.frame_overlay.borrow().as_ref() {
            a.queue_draw();
        }
        self.rebuild_frame_list();
        let mut thumbs = vec![idx];
        thumbs.extend(fresh);
        self.spawn_thumbnails(thumbs);
        self.schedule_autosave();
        self.show_toast(&match rects.len() {
            1 => tr("Found 1 frame").to_owned(),
            n => tr_format!("Found {n} frames", n = n),
        });
    }

    fn rename_frame(&self) {
        let Some(idx) = self.selected() else { return };
        let Some(id) = self.frame_id(idx) else { return };
        let name = self.imp().roll.borrow().as_ref().and_then(|r| r.frame(idx)?.label.clone()).unwrap_or_default();
        let entry = gtk::Entry::builder().text(&name).max_length(160).placeholder_text(tr("Frame name")).activates_default(true).build();
        let dialog = adw::MessageDialog::builder().transient_for(self).modal(true).heading(tr("Rename Frame")).build();
        dialog.set_extra_child(Some(&entry));
        dialog.add_response("cancel", tr("Cancel"));
        dialog.add_response("ok", tr("Rename"));
        dialog.set_response_appearance("ok", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("ok"));
        dialog.set_close_response("cancel");
        let weak = self.downgrade();
        let input = entry.clone();
        dialog.connect_response(Some("ok"), move |_, _| {
            let Some(win) = weak.upgrade() else { return };
            let name = input.text();
            if let Some(frame) = win.imp().roll.borrow_mut().as_mut().and_then(|r| r.frame_mut(idx)).filter(|f| f.id == id) {
                frame.label = (!name.trim().is_empty()).then(|| name.trim().to_owned());
            }
            win.rebuild_frame_list();
            win.schedule_autosave();
        });
        dialog.present();
        entry.grab_focus();
        entry.select_region(0, -1);
    }

    fn removable(&self, indices: &[u32]) -> bool {
        let imp = self.imp();
        let protected = imp.scan_target.get().is_some_and(|i| indices.contains(&i))
            || imp.batch.borrow().iter().any(|i| indices.contains(i))
            || imp.export_jobs.borrow().iter().any(|job| {
                self.frame_id(job.frame).as_ref() == Some(&job.frame_id)
                    && indices.contains(&job.frame)
                    && matches!(job.state, super::export::JobState::Queued | super::export::JobState::Running)
            })
            || imp.analysing.get();
        if protected {
            self.show_toast(tr("A selected frame is in use. Wait for it to finish."));
        }
        !protected
    }

    fn confirm_delete_frames(&self) {
        let targets = self.selected_indices();
        if targets.is_empty() || !self.removable(&targets) {
            return;
        }
        let count = targets.len();
        let ids: Vec<_> = targets.iter().map(|idx| self.frame_id(*idx)).collect();
        let title = if count == 1 { tr("Delete Frame?").to_owned() } else { tr_format!("Delete {count} Frames?", count = count) };
        let dialog = adw::MessageDialog::builder()
            .transient_for(self)
            .modal(true)
            .heading(&title)
            .body(tr("The selected frames and their unshared scans will be deleted from this roll. This cannot be undone."))
            .build();
        dialog.add_response("cancel", tr("Cancel"));
        dialog.add_response("delete", tr("Delete"));
        dialog.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");
        let weak = self.downgrade();
        dialog.connect_response(Some("delete"), move |_, _| {
            let Some(win) = weak.upgrade() else { return };
            if win.removable(&targets) && targets.iter().zip(&ids).all(|(&idx, id)| win.frame_id(idx) == *id) {
                win.delete_frames(&targets);
            }
        });
        dialog.present();
    }

    fn delete_frames(&self, targets: &[u32]) {
        let imp = self.imp();
        let Some(mut roll) = imp.roll.borrow().clone() else { return };
        let Some(root) = imp.roll_root.borrow().clone() else { return };
        let pos = roll.frames.iter().position(|f| targets.contains(&f.index)).unwrap_or_default();
        let mut files = std::collections::HashSet::new();
        for &idx in targets {
            if let Some(frame) = roll.delete_frame(idx) {
                files.extend(frame.preview);
                files.extend(frame.raw.map(|raw| raw.filename));
            }
        }
        let neighbour = roll.frames.get(pos.min(roll.frames.len().saturating_sub(1))).map(|f| f.index);
        for f in &roll.frames {
            if let Some(p) = &f.preview {
                files.remove(p);
            }
            if let Some(raw) = &f.raw {
                files.remove(&raw.filename);
            }
        }
        // Never unlink files if the new roll.json could not be committed.
        let store = RollStore::from_parts(root, roll);
        if let Err(e) = store.save() {
            self.show_error(tr("The roll could not be saved"), &e.to_string());
            return;
        }
        imp.roll.replace(Some(store.roll));
        for file in files {
            if let Some(path) = self.raw_file(&file)
                && let Err(e) = std::fs::remove_file(path)
            {
                self.show_toast(&tr_format!("Could not remove scan: {e}", e = e));
            }
        }
        for idx in targets {
            imp.thumbs.borrow_mut().remove(idx);
            imp.thumb_negative.borrow_mut().remove(idx);
            imp.preview_view.borrow_mut().remove(idx);
            imp.histories.borrow_mut().remove(idx);
            if imp.history_key.get() == *idx {
                imp.history.replace(Default::default());
                imp.history_key.set(0);
            }
        }
        self.select_only(neighbour);
        self.rebuild_frame_list();
        if let Some(idx) = neighbour {
            self.load_selected_frame(idx);
        } else {
            self.clear_canvas();
            self.take_advance();
            self.set_page(if self.device_ready() { "insert-film" } else { "no-scanner" });
        }
        self.schedule_autosave();
    }

    fn duplicate_frame(&self) {
        let targets = self.selected_indices();
        if targets.is_empty() || !self.removable(&targets) {
            return;
        }
        let new: Vec<_> = targets.into_iter().filter_map(|idx| self.imp().roll.borrow_mut().as_mut().and_then(|r| r.duplicate_frame(idx))).collect();
        if let Some(idx) = new.first().copied() {
            self.set_selection(new.clone(), Some(idx));
            self.rebuild_frame_list();
            self.load_selected_frame(idx);
            self.spawn_thumbnails(new);
            self.schedule_autosave();
        }
    }

    fn toggle_rating(&self, rating: i8) {
        let indices = self.selected_indices();
        if indices.is_empty() {
            return;
        }
        self.remember_group();
        if let Some(roll) = self.imp().roll.borrow_mut().as_mut() {
            let reset = indices.iter().all(|i| roll.frame(*i).is_some_and(|f| f.rating == Some(rating)));
            for idx in indices {
                if let Some(f) = roll.frame_mut(idx) {
                    f.rating = Some(if reset { 0 } else { rating });
                }
            }
        }
        self.rebuild_frame_list();
        self.schedule_autosave();
    }

    // ── Open Raw Scans ────────────────────────────────────────────────────────

    /// Copy raw scans into a new roll, one frame each, and open it.
    pub(super) fn import_raw_files(&self, sources: Vec<PathBuf>) {
        if sources.is_empty() || !self.can_change_roll() {
            return;
        }
        let empty = self.imp().roll.borrow().as_ref().is_some_and(|r| r.frames.is_empty());
        if !empty && !self.create_roll_folder(tr("Imported Scans"), false) {
            return;
        }
        let Some(root) = self.imp().roll_root.borrow().clone() else { return };
        let store = RollStore::from_parts(root, Roll::new(""));
        let jobs: Vec<(u32, PathBuf, PathBuf)> = sources.into_iter().enumerate().map(|(i, src)| (i as u32 + 1, src, store.scan_path(i as u32 + 1))).collect();

        self.show_toast(tr("Importing…"));
        self.set_busy(true);
        let weak = self.downgrade();
        glib::MainContext::default().spawn_local(async move {
            let done = gio::spawn_blocking(move || {
                jobs.into_iter()
                    .map(|(idx, src, dest)| {
                        let r = RawReader::read_for_import(&src)
                            .and_then(|(b, has_ir)| {
                                RawWriter::write_scan(&b, &dest)?;
                                Ok((b.width, b.effective_height(), b.depth, b.channels, has_ir))
                            })
                            .map_err(|e| e.to_string());
                        (idx, src, dest, r)
                    })
                    .collect::<Vec<_>>()
            })
            .await;
            let Some(win) = weak.upgrade() else { return };
            win.set_busy(false);
            let Ok(done) = done else {
                win.show_toast(tr("Import failed"));
                return;
            };

            let mut failures = Vec::new();
            if let Some(roll) = win.imp().roll.borrow_mut().as_mut() {
                for (idx, src, dest, result) in done {
                    let stem = src.file_stem().map(|s| s.to_string_lossy().into_owned());
                    match result {
                        Ok((w, h, depth, channels, has_ir)) => {
                            let mut f = Frame::new(idx);
                            f.label = stem;
                            f.state = FrameState::Scanned;
                            f.raw = Some(nv_store::RawRef {
                                filename: dest.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                                scan: nv_store::model::ScanSettings {
                                    scanner: String::new(),
                                    resolution_dpi: 0, // unknown for imported files
                                    depth,
                                    channels,
                                    scanned_at: now_iso(),
                                },
                                has_ir,
                                width_px: w,
                                height_px: h,
                            });
                            roll.frames.push(f);
                        }
                        Err(e) => failures.push(format!("{}: {e}", stem.unwrap_or_default())),
                    }
                }
            }
            if !failures.is_empty() {
                win.show_toast(&tr_format!("Could not import {}", failures.join("; ")));
            }
            win.rebuild_frame_list();
            win.set_page("canvas");
            if let Some(first) = win.all_frame_indices().first().copied() {
                win.select_frame(first);
            }
            win.spawn_thumbnails(win.all_frame_indices());
            win.schedule_autosave();

            // Headless hook: NV_EXPORT_DIR=/some/dir exports every imported frame there.
            if let Some(dir) = std::env::var_os("NV_EXPORT_DIR") {
                if let Some(roll) = win.imp().roll.borrow_mut().as_mut() {
                    roll.settings.export.folder = Some(PathBuf::from(dir));
                }
                win.queue_export(&win.all_frame_indices());
            }
        });
    }

    /// Open a roll that has just been read from disk.
    pub(super) fn show_opened_roll(&self) {
        self.imp().dirty_thumbs.borrow_mut().clear();
        self.imp().thumb_version.borrow_mut().clear();
        self.imp().thumbs.borrow_mut().clear();
        self.imp().thumb_negative.borrow_mut().clear();
        self.rebuild_frame_list();
        self.clear_canvas();
        self.set_page(if self.device_ready() { "insert-film" } else { "no-scanner" });
        let all = self.all_frame_indices();
        if let Some(first) = all.first().copied() {
            self.select_frame(first);
        }
        self.spawn_thumbnails(all);
    }
}

/// The frame as a positive, longest side at most twice `THUMB_SIDE`: the picture rendered
/// through the frame's own film settings. The film base is read off the whole image, so a
/// frame cut from a preview of several still finds the rebate.
fn positive_thumbnail(src: &Source, mut params: nv_process::ProcessParams) -> Option<(u32, u32, Vec<u8>)> {
    // Dust repair is not worth its time at this size.
    params.dust.mode = nv_process::DustMode::Off;
    params.conversion.region = None;
    let side = THUMB_SIDE as usize * 2;
    let (whole, region) = if src.is_preview {
        let buf = RawReader::read(&src.path).ok()?;
        let whole = nv_process::Proxy::from_raw(&buf, 1 << 16);
        let region = src.crop.and_then(|c| geom::crop_to_rect(c, buf.width, buf.effective_height())).map(|[x0, y0, x1, y1]| {
            let (bw, bh) = (buf.width as usize, buf.effective_height() as usize);
            let (x, y) = ((x0 * bw as f64) as usize, (y0 * bh as f64) as usize);
            nv_process::Proxy::from_raw_region(&buf, x, y, ((x1 * bw as f64).ceil() as usize).saturating_sub(x), ((y1 * bh as f64).ceil() as usize).saturating_sub(y))
        });
        (whole, region)
    } else {
        (RawReader::proxy(&src.path, 1 << 18).ok()?.0, None)
    };
    if params.conversion.film_base.is_none() {
        params.conversion.film_base = Some(nv_process::estimate_film_base_proxy(&whole));
    }
    let picture = region.unwrap_or(whole);
    if picture.width == 0 || picture.height == 0 {
        return None;
    }
    let small = super::guided_ui::reduced(&picture, side);
    let rgb = nv_process::render(&small, &params);
    let rgba = rgb.as_chunks::<3>().0.iter().flat_map(|p| [p[0], p[1], p[2], 255]).collect();
    Some((small.width as u32, small.height as u32, rgba))
}

/// Describe the saved capture, independently of the resolution chosen for the next scan.
fn scan_quality(frame: &Frame, scanning: bool) -> String {
    if scanning {
        return tr("Scanning…").to_owned();
    }
    let Some(raw) = &frame.raw else {
        if frame.preview.is_none() {
            return tr("No preview yet").to_owned();
        }
        let preview = tr("Preview");
        return match (frame.preview_dpi, frame.preview_size) {
            (Some(dpi), _) => format!("{preview}\n{}", super::scan_settings::dpi_label(dpi)),
            (_, Some([w, h])) => format!("{preview}\n{w}×{h} px"),
            _ => preview.to_owned(),
        };
    };
    // Imported files have no recorded scan resolution.
    let mut quality = match raw.scan.resolution_dpi {
        0 => format!("{}×{} px", raw.width_px, raw.height_px),
        dpi => super::scan_settings::dpi_label(dpi),
    };
    if matches!(raw.scan.depth, 8 | 16) {
        quality.push('\n');
        quality.push_str(if raw.scan.depth == 16 { tr("16 bit") } else { tr("8 bit") });
    }
    if raw.has_ir {
        quality.push_str(" · IR");
    }
    quality
}

fn fill_frame_row(
    row: &gtk::ListBoxRow,
    frame: &Frame,
    thumb: Option<&gdk::Texture>,
    negative: bool,
    scanning: bool,
    on_toggle: impl Fn(bool) + 'static,
) -> (gtk::Picture, gtk::Image) {
    // All rows retain the same height when a portrait is rotated.
    let placeholder = gtk::Image::from_icon_name("image-x-generic-symbolic");
    placeholder.set_opacity(if thumb.is_some() { 0.0 } else { 1.0 });
    let preview = gtk::Overlay::builder().width_request(64).height_request(56).child(&placeholder).build();
    let picture = gtk::Picture::builder().can_shrink(true).content_fit(gtk::ContentFit::Contain).build();
    picture.set_paintable(thumb);
    preview.add_overlay(&picture);

    let title = match &frame.label {
        Some(l) => format!("{} · {l}", frame.index),
        None => frame.index.to_string(),
    };
    let label = gtk::Label::builder().label(&title).xalign(0.0).hexpand(true).ellipsize(gtk::pango::EllipsizeMode::End).build();

    let state_icon = match frame.state {
        FrameState::Empty => "circle-outline-thick-symbolic",
        FrameState::Previewed => "image-x-generic-symbolic",
        FrameState::Scanned => "emblem-ok-symbolic",
        FrameState::NeedsRescan => "view-refresh-symbolic",
        FrameState::Exported => "emblem-shared-symbolic",
    };
    let state = gtk::Image::from_icon_name(state_icon);
    state.set_tooltip_text(Some(match frame.state {
        FrameState::Empty => tr("No preview yet"),
        FrameState::Previewed => tr("Previewed"),
        FrameState::Scanned => tr("Scanned"),
        FrameState::NeedsRescan => tr("Needs rescan"),
        FrameState::Exported => tr("Exported"),
    }));

    let row_box = gtk::Box::builder().spacing(8).margin_start(6).margin_end(6).margin_top(4).margin_bottom(4).build();
    row_box.append(&preview);
    let summary = gtk::Box::builder().orientation(gtk::Orientation::Vertical).valign(gtk::Align::Center).hexpand(true).build();
    let status = gtk::Box::builder().spacing(4).build();
    label.set_tooltip_text(Some(&title));
    label.add_css_class("heading");
    summary.append(&label);
    let quality = gtk::Label::builder().label(scan_quality(frame, scanning)).xalign(0.0).wrap(true).css_classes(["caption", "dim-label"]).build();
    summary.append(&quality);
    summary.append(&status);
    row_box.append(&summary);
    if frame.rating == Some(1) {
        let star = gtk::Image::from_icon_name("starred-symbolic");
        star.set_tooltip_text(Some(tr("Kept")));
        status.append(&star);
    }
    let neg_toggle = gtk::ToggleButton::builder()
        .label(tr("Neg"))
        .active(negative)
        .valign(gtk::Align::Center)
        .css_classes(["flat", "caption"])
        .tooltip_text(tr("Show the negative as scanned instead of the picture"))
        .build();
    neg_toggle.connect_toggled(move |b| on_toggle(b.is_active()));
    status.append(&neg_toggle);
    if scanning {
        status.append(&gtk::Spinner::builder().spinning(true).tooltip_text(tr("Scanning this frame")).build());
    } else {
        status.append(&state);
    }

    row.set_child(Some(&row_box));
    row.remove_css_class("dim-label");
    if frame.rating == Some(-1) {
        row.add_css_class("dim-label");
        label.set_label(&tr_format!("{title} (rejected)", title = title));
    }
    (picture, placeholder)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_quality_tracks_the_frame_from_preview_to_export() {
        let mut frame = Frame::new(1);
        assert_eq!(scan_quality(&frame, false), tr("No preview yet"));
        frame.preview = Some("preview.tif".into());
        frame.state = FrameState::Previewed;
        assert_eq!(scan_quality(&frame, false), tr("Preview"));
        frame.preview_size = Some([1284, 885]);
        assert_eq!(scan_quality(&frame, false), format!("{}\n1284×885 px", tr("Preview")));
        frame.preview_dpi = Some(900);
        assert_eq!(scan_quality(&frame, false), format!("{}\n{}", tr("Preview"), super::super::scan_settings::dpi_label(900)));
        assert_eq!(scan_quality(&frame, true), tr("Scanning…"));
        frame.raw = Some(nv_store::RawRef {
            filename: "scan.tif".into(),
            scan: nv_store::model::ScanSettings { scanner: String::new(), resolution_dpi: 3600, depth: 16, channels: 4, scanned_at: String::new() },
            has_ir: true,
            width_px: 5100,
            height_px: 3400,
        });
        frame.state = FrameState::Exported;
        assert_eq!(scan_quality(&frame, false), format!("{}\n{} · IR", super::super::scan_settings::dpi_label(3600), tr("16 bit")));
    }

    #[test]
    fn scan_quality_uses_pixels_for_imports_without_resolution() {
        let mut frame = Frame::new(1);
        frame.state = FrameState::Scanned;
        frame.raw = Some(nv_store::RawRef {
            filename: "import.tif".into(),
            scan: nv_store::model::ScanSettings { scanner: String::new(), resolution_dpi: 0, depth: 8, channels: 3, scanned_at: String::new() },
            has_ir: false,
            width_px: 864,
            height_px: 645,
        });
        assert_eq!(scan_quality(&frame, false), format!("864×645 px\n{}", tr("8 bit")));
    }
}
