//! Exporting from the window: queueing jobs, the queue popover in the header,
//! and what happens when an export finishes.

use crate::i18n::tr;
use adw::prelude::*;
use adw::subclass::prelude::ObjectSubclassIsExt;
use nv_export::{ExportSettings, NameContext, render_template};
use nv_store::{ExportRecord, FrameState, Roll, RollStore};

use super::Window;
use crate::export_queue::{ExportEvent, ExportJob, ExportQueue, UploadSpec};

#[derive(Debug, Clone, PartialEq)]
pub enum JobState {
    Queued,
    Running,
    Done(std::path::PathBuf),
    Failed(String),
    Cancelled,
}

/// Where a picture's trip to Google Photos has got to.
#[derive(Debug, Clone, PartialEq)]
pub enum UploadState {
    /// Not going there.
    No,
    /// Waiting for the export to finish.
    Waiting,
    Sending,
    /// In the library; the link opens it, when Google gave one.
    Done(Option<String>),
    Failed {
        message: String,
        sign_in_needed: bool,
    },
}

impl UploadState {
    fn active(&self) -> bool {
        matches!(self, UploadState::Waiting | UploadState::Sending)
    }
}

#[derive(Debug, Clone)]
pub struct JobInfo {
    pub id: u64,
    pub frame: u32,
    pub frame_id: String,
    pub roll_root: std::path::PathBuf,
    pub roll_id: String,
    pub settings: ExportSettings,
    pub label: String,
    pub state: JobState,
    pub fraction: f32,
    pub upload: UploadState,
    pub immich: Option<crate::immich::Transfer>,
    /// How the picture is sent, kept to try again.
    pub spec: Option<UploadSpec>,
}

fn today() -> String {
    glib::DateTime::now_local().ok().and_then(|d| d.format("%Y-%m-%d").ok()).map(|s| s.to_string()).unwrap_or_default()
}

fn now_iso() -> String {
    glib::DateTime::now_utc().ok().and_then(|d| d.format_iso8601().ok()).map(|s| s.to_string()).unwrap_or_default()
}

/// Folder names the roll's name can safely become.
fn folder_safe(name: &str) -> String {
    let s: String = name.chars().map(|c| if c == '/' || c == '\\' || c.is_control() { '_' } else { c }).collect();
    let s = s.trim().trim_start_matches('.').to_owned();
    if s.is_empty() { tr("Roll").into() } else { s }
}

impl Window {
    pub(super) fn exports_active(&self) -> bool {
        self.imp().export_jobs.borrow().iter().any(|job| {
            matches!(job.state, JobState::Queued | JobState::Running)
                || (matches!(job.state, JobState::Done(_)) && (job.upload.active() || job.immich.as_ref().is_some_and(crate::immich::Transfer::active)))
        })
    }
    /// Start the export thread, listen to it, and register the actions.
    pub(super) fn setup_export(&self) {
        let queue = ExportQueue::spawn();
        let events = queue.events.clone();
        let _ = self.imp().export_queue.set(queue);

        let weak = self.downgrade();
        glib::MainContext::default().spawn_local(async move {
            while let Ok(ev) = events.recv().await {
                match weak.upgrade() {
                    Some(win) => win.handle_export_event(ev),
                    None => break,
                }
            }
        });

        let open = gio::SimpleAction::new("export", None);
        let weak = self.downgrade();
        open.connect_activate(move |_, _| {
            if let Some(win) = weak.upgrade() {
                win.open_export_dialog();
            }
        });
        self.add_action(&open);

        for (name, f) in [
            ("film-create", Window::open_film_profile_dialog as fn(&Window)),
            ("film-import", Window::import_film_profile),
            ("film-export", Window::export_film_profile),
            ("film-delete", Window::delete_film_profile),
        ] {
            let action = gio::SimpleAction::new(name, None);
            let weak = self.downgrade();
            action.connect_activate(move |_, _| {
                if let Some(win) = weak.upgrade() {
                    f(&win);
                }
            });
            self.add_action(&action);
        }

        let guided = gio::SimpleAction::new("guided", None);
        let weak = self.downgrade();
        guided.connect_activate(move |_, _| {
            if let Some(win) = weak.upgrade() {
                win.open_guided();
            }
        });
        self.add_action(&guided);

        let metadata = gio::SimpleAction::new("metadata", None);
        let weak = self.downgrade();
        metadata.connect_activate(move |_, _| {
            if let Some(win) = weak.upgrade() {
                win.open_metadata_dialog();
            }
        });
        self.add_action(&metadata);

        let calibrate = gio::SimpleAction::new("calibrate", None);
        let weak = self.downgrade();
        calibrate.connect_activate(move |_, _| {
            if let Some(win) = weak.upgrade() {
                win.open_calibrate_dialog();
            }
        });
        self.add_action(&calibrate);

        let show = gio::SimpleAction::new("show-in-files", Some(&String::static_variant_type()));
        let weak = self.downgrade();
        show.connect_activate(move |_, target| {
            let (Some(win), Some(path)) = (weak.upgrade(), target.and_then(|t| t.get::<String>())) else { return };
            gtk::FileLauncher::new(Some(&gio::File::for_path(path))).open_containing_folder(Some(&win), None::<&gio::Cancellable>, |_| {});
        });
        self.add_action(&show);

        let retry = gio::SimpleAction::new("retry-upload", Some(&u64::static_variant_type()));
        let weak = self.downgrade();
        retry.connect_activate(move |_, target| {
            if let (Some(win), Some(id)) = (weak.upgrade(), target.and_then(|t| t.get::<u64>())) {
                win.retry_upload(id);
            }
        });
        self.add_action(&retry);

        let sign_in = gio::SimpleAction::new("google-sign-in", None);
        let weak = self.downgrade();
        sign_in.connect_activate(move |_, _| {
            if let Some(win) = weak.upgrade() {
                let w = win.downgrade();
                win.google_sign_in(std::rc::Rc::new(move |r| {
                    if let Some(win) = w.upgrade() {
                        match r {
                            Ok(()) => win.show_toast(tr("Signed in to Google Photos")),
                            Err(e) if e.is_empty() => {}
                            Err(e) => win.show_toast(&tr_format!("Could not sign in: {e}", e = e)),
                        }
                    }
                }));
            }
        });
        self.add_action(&sign_in);

        let clear = gio::SimpleAction::new("clear-finished-exports", None);
        let weak = self.downgrade();
        clear.connect_activate(move |_, _| {
            if let Some(win) = weak.upgrade() {
                win.imp()
                    .export_jobs
                    .borrow_mut()
                    .retain(|j| matches!(j.state, JobState::Queued | JobState::Running) || j.upload.active() || j.immich.as_ref().is_some_and(crate::immich::Transfer::active));
                win.refresh_queue_ui();
            }
        });
        self.add_action(&clear);
    }

    /// The roll's export settings (the defaults for a roll that has none yet).
    pub(super) fn export_settings(&self) -> ExportSettings {
        self.imp().roll.borrow().as_ref().map(|r| r.settings.export.clone()).unwrap_or_default()
    }

    pub(super) fn roll_name(&self) -> String {
        self.imp().roll.borrow().as_ref().map(|r| r.name.clone()).unwrap_or_else(|| tr("Roll").into())
    }

    /// Where exports go: the chosen folder, else `~/Pictures/Scans/<roll>`.
    pub(super) fn export_folder(&self, settings: &ExportSettings) -> std::path::PathBuf {
        settings
            .folder
            .clone()
            .unwrap_or_else(|| glib::user_special_dir(glib::UserDirectory::Pictures).unwrap_or_else(glib::home_dir).join("Scans").join(folder_safe(&self.roll_name())))
    }

    /// The file name (no extension) `frame` would be exported under.
    pub(super) fn export_stem(&self, frame: u32, template: &str) -> Result<String, nv_export::NameError> {
        let roll = self.imp().roll.borrow();
        let f = roll.as_ref().and_then(|r| r.frame(frame));
        render_template(
            template,
            &NameContext { roll: self.roll_name(), frame, label: f.and_then(|f| f.label.clone()), film: roll.as_ref().and_then(|r| r.film_stock.clone()), date: today() },
        )
    }

    /// The roll's metadata and what is known about frame `idx`, shared by XMP and DNG tags.
    pub(super) fn frame_metadata(&self, idx: u32, settings: &ExportSettings) -> (nv_export::metadata::Metadata, nv_export::metadata::FrameInfo) {
        let roll = self.imp().roll.borrow();
        let mut meta = settings.metadata.clone();
        let Some(roll) = roll.as_ref() else { return (meta, Default::default()) };
        let frame = roll.frame(idx);
        if let Some(f) = frame {
            f.metadata.apply_to(&mut meta);
        }
        let scan = frame.and_then(|f| f.raw.as_ref()).map(|r| &r.scan);
        if meta.scanner.trim().is_empty() {
            meta.scanner = match scan {
                Some(s) if !s.scanner.is_empty() || s.resolution_dpi == 0 => s.scanner.clone(),
                _ => roll.device_id.clone().unwrap_or_default(),
            };
        }
        let info = nv_export::metadata::FrameInfo {
            roll: roll.name.clone(),
            frame_number: Some(idx),
            label: frame.and_then(|f| f.label.clone()).unwrap_or_default(),
            scanner: meta.scanner.clone(),
            resolution_dpi: scan.map(|s| s.resolution_dpi),
            scan_date: scan.map(|s| s.scanned_at.clone()).unwrap_or_default(),
            film_profile: {
                // A generic profile says nothing about the film.
                let p = self.effective_params(idx).profile;
                if p.vendor == "Generic" { String::new() } else { format!("{} {}", p.vendor, p.name) }
            },
        };
        if meta.film_stock.trim().is_empty() {
            meta.film_stock = roll.film_stock.clone().unwrap_or_default();
        }
        (meta.for_export(), info)
    }

    /// Queue the frames' scans for export with the roll's export settings.
    /// Frames that have not been scanned are skipped, and the toast says so.
    pub(super) fn queue_export(&self, frames: &[u32]) {
        self.queue_destinations(frames, None, false);
    }

    pub(super) fn queue_destinations(&self, frames: &[u32], immich: Option<crate::immich::Destination>, omit_location: bool) {
        // Uploading needs the saved sign-in, which lives in the keyring: fetch it first.
        if self.export_settings().google_photos && !self.imp().google_token_checked.get() {
            let frames = frames.to_vec();
            let original = self.imp().roll_root.borrow().clone();
            self.with_google_token(move |win| {
                if *win.imp().roll_root.borrow() == original {
                    win.queue_destinations(&frames, immich.clone(), omit_location);
                } else {
                    win.show_toast(tr("The roll changed before export could start"));
                }
            });
            return;
        }
        self.enqueue_frames(frames, self.export_settings().normalised(), immich, omit_location, false);
    }

    /// Keep the folder and name for this job only. No account lookup,
    /// automatic exports, metadata or upload destination is involved.
    pub(super) fn queue_dust_pairs(&self, frames: &[u32], choice: ExportSettings) {
        let settings = ExportSettings { folder: choice.folder, template: choice.template, after_scan: false, embed_metadata: false, ..Default::default() };
        self.enqueue_frames(frames, settings, None, true, true);
    }

    fn enqueue_frames(&self, frames: &[u32], settings: ExportSettings, immich: Option<crate::immich::Destination>, omit_location: bool, dust_pair: bool) {
        let Some(queue) = self.imp().export_queue.get() else { return };
        let Some(roll_root) = self.imp().roll_root.borrow().clone() else { return };
        let Some(roll_id) = self.imp().roll.borrow().as_ref().map(|r| r.id.clone()) else { return };
        let mut no_upload = false;
        let dir = self.export_folder(&settings);

        let (mut queued, mut unscanned) = (0, Vec::new());
        for &idx in frames {
            let raw = self.imp().roll.borrow().as_ref().and_then(|r| r.frame(idx)?.raw.as_ref().map(|raw| raw.filename.clone()));
            let Some(raw) = raw.and_then(|name| self.raw_file(&name)) else {
                unscanned.push(idx);
                continue;
            };
            let stem = match self.export_stem(idx, &settings.template) {
                Ok(s) => s,
                Err(e) => {
                    self.show_toast(&tr_format!("Cannot name frame {idx}: {e}", idx = idx, e = e));
                    continue;
                }
            };
            let id = self.imp().next_export_id.get() + 1;
            self.imp().next_export_id.set(id);
            let mut label = tr_format!("Frame {idx}", idx = idx);
            if dust_pair {
                label.push_str(&format!(" · {}", tr("Photo and dust mask")));
            }
            let upload = self.upload_spec(idx, &settings);
            no_upload |= settings.google_photos && upload.is_none();
            // Resolve once, before enqueueing. Local tags, the history and
            // Immich must agree even if the user later edits another roll.
            let (mut meta, info) = self.frame_metadata(idx, &settings);
            if omit_location {
                meta.private_location = true;
                meta = meta.for_export();
            }
            let mut file_settings = settings.clone();
            file_settings.metadata = if settings.embed_metadata { meta } else { Default::default() };
            let xmp = settings.embed_metadata.then(|| nv_export::metadata::xmp_packet(&file_settings.metadata, &info));
            let dng = (settings.embed_metadata && settings.format == nv_export::ExportFormat::Dng)
                .then(|| nv_export::dng::DngInfo::from_metadata(&file_settings.metadata, &info, Some(self.effective_params(idx).profile.iso)));
            self.imp().export_jobs.borrow_mut().push(JobInfo {
                id,
                frame: idx,
                frame_id: self.frame_id(idx).unwrap_or_default(),
                roll_root: roll_root.clone(),
                roll_id: roll_id.clone(),
                settings: file_settings.clone(),
                label: label.clone(),
                state: JobState::Queued,
                fraction: 0.0,
                upload: if upload.is_some() { UploadState::Waiting } else { UploadState::No },
                spec: upload.clone(),
                immich: immich.clone().map(|mut destination| {
                    destination.metadata &= settings.embed_metadata;
                    self.immich_transfer(idx, &file_settings.metadata, &info, destination)
                }),
            });
            queue.enqueue(ExportJob {
                id,
                frame: idx,
                label,
                raw,
                params: self.effective_params(idx),
                orientation: self.orientation_of(idx),
                angle: self.angle_of(idx),
                xmp,
                dng,
                settings: file_settings,
                dust_pair,
                dir: dir.clone(),
                stem,
                upload,
            });
            queued += 1;
        }
        self.refresh_queue_ui();
        if no_upload && queued > 0 {
            self.warn_no_upload();
        }
        if queued == 0 && !unscanned.is_empty() {
            self.show_toast(tr("Nothing to export: scan the frame first"));
        } else if !unscanned.is_empty() {
            self.show_toast(&tr_format!("Skipped {} frame(s) that have not been scanned", unscanned.len()));
        }
    }

    /// Google Photos was asked for but cannot be used: say why, once, and offer the way out.
    fn warn_no_upload(&self) {
        let cfg = crate::google::oauth_config(&self.imp().prefs.borrow());
        let toast = if !cfg.is_set() {
            adw::Toast::new(tr("Exported, but not sent to Google Photos: no Google client is set up (Preferences)"))
        } else if !self.google_signed_in() {
            let t = adw::Toast::new(tr("Exported, but not sent to Google Photos: you are not signed in"));
            t.set_button_label(Some(tr("Sign In")));
            t.set_action_name(Some("win.google-sign-in"));
            t
        } else {
            return; // only rejected frames were left out
        };
        if let Some(o) = self.imp().toast_overlay.borrow().as_ref() {
            o.add_toast(toast);
        }
    }

    /// Send a written picture to Google Photos again.
    fn retry_upload(&self, id: u64) {
        let job = self.imp().export_jobs.borrow().iter().find(|j| j.id == id).cloned();
        let (Some(job), Some(queue)) = (job, self.imp().export_queue.get()) else { return };
        let (JobState::Done(path), Some(spec)) = (job.state, job.spec) else { return };
        let Some(spec) = self.refreshed_spec(spec) else {
            self.warn_no_upload();
            return;
        };
        if let Some(j) = self.imp().export_jobs.borrow_mut().iter_mut().find(|j| j.id == id) {
            j.upload = UploadState::Waiting;
            j.spec = Some(spec.clone());
        }
        queue.retry_upload(id, path, spec);
        self.refresh_queue_ui();
    }

    fn handle_export_event(&self, ev: ExportEvent) {
        let set = |id: u64, f: &dyn Fn(&mut JobInfo)| {
            if let Some(j) = self.imp().export_jobs.borrow_mut().iter_mut().find(|j| j.id == id) {
                f(j);
            }
        };
        match ev {
            ExportEvent::Started { id } => set(id, &|j| j.state = JobState::Running),
            ExportEvent::Progress { id, fraction } => set(id, &|j| j.fraction = fraction),
            ExportEvent::Cancelled { id } => set(id, &|j| {
                j.state = JobState::Cancelled;
                j.upload = UploadState::No;
                j.immich = None;
            }),
            ExportEvent::Failed { id, message } => {
                let label = self.imp().export_jobs.borrow().iter().find(|j| j.id == id).map(|j| j.label.clone()).unwrap_or_default();
                set(id, &|j| {
                    j.state = JobState::Failed(message.clone());
                    j.upload = UploadState::No;
                    j.immich = None;
                });
                self.show_toast(&tr_format!("Could not export {label}: {message}", label = label, message = message));
            }
            ExportEvent::Uploading { id } => {
                // One toast when a run of uploads starts, not one per picture.
                let (first, pending, label) = {
                    let jobs = self.imp().export_jobs.borrow();
                    (
                        !jobs.iter().any(|j| j.upload == UploadState::Sending),
                        jobs.iter().filter(|j| j.upload.active()).count(),
                        jobs.iter().find(|j| j.id == id).map(|j| j.label.clone()).unwrap_or_default(),
                    )
                };
                set(id, &|j| j.upload = UploadState::Sending);
                if first {
                    self.show_toast(&if pending > 1 {
                        tr_format!("Sending {pending} pictures to Google Photos…", pending = pending)
                    } else {
                        tr_format!("Sending {label} to Google Photos…", label = label)
                    });
                }
            }
            ExportEvent::Uploaded { id, url } => {
                set(id, &|j| j.upload = UploadState::Done(url.clone()));
                // Said once the run is over; a failure has its own toast.
                if !self.imp().export_jobs.borrow().iter().any(|j| j.upload.active()) {
                    self.show_toast(tr("Added to your Google Photos library"));
                }
            }
            ExportEvent::AlbumCreated { title, id, job_id } => {
                if let Some(job) = self.imp().export_jobs.borrow().iter().find(|j| j.id == job_id) {
                    self.remember_album(&job.roll_root, &title, &id);
                }
            }
            ExportEvent::UploadFailed { id, message, sign_in_needed } => {
                let label = self.imp().export_jobs.borrow().iter().find(|j| j.id == id).map(|j| j.label.clone()).unwrap_or_default();
                set(id, &|j| j.upload = UploadState::Failed { message: message.clone(), sign_in_needed });
                let toast = adw::Toast::new(&tr_format!("{label} was exported but not sent to Google Photos: {message}", label = label, message = message));
                toast.set_use_markup(false);
                if sign_in_needed {
                    self.google_forget_token();
                    toast.set_button_label(Some(tr("Sign In")));
                    toast.set_action_name(Some("win.google-sign-in"));
                }
                if let Some(o) = self.imp().toast_overlay.borrow().as_ref() {
                    o.add_toast(toast);
                }
            }
            ExportEvent::Done { id, report, mask } => {
                let job = self.imp().export_jobs.borrow().iter().find(|j| j.id == id).cloned();
                set(id, &|j| {
                    j.state = JobState::Done(report.path.clone());
                    j.fraction = 1.0;
                });
                if let Some(mask) = mask {
                    // This working copy is separate from the roll's normal
                    // exports and does not change the frame's completion state.
                    let photo = report.path.file_name().unwrap_or_default().to_string_lossy();
                    let mask = mask.file_name().unwrap_or_default().to_string_lossy();
                    self.show_exported(&report.path, &format!("{photo} + {mask}"));
                } else if let Some(job) = job {
                    self.finish_export(&job, &report);
                    if job.immich.is_some() {
                        self.next_immich();
                    }
                }
            }
        }
        self.refresh_queue_ui();
    }

    /// An export finished: the frame is "exported", the roll remembers it,
    /// and the toast offers the folder.
    fn finish_export(&self, job: &JobInfo, report: &nv_export::ExportReport) {
        let mark = |roll: &mut Roll| {
            if roll.id == job.roll_id
                && let Some(f) = roll.frame_mut(job.frame).filter(|f| f.id == job.frame_id)
            {
                f.state = FrameState::Exported;
                return true;
            }
            false
        };
        let record = ExportRecord {
            frame: job.frame,
            file: report.path.to_string_lossy().into_owned(),
            width: report.width,
            height: report.height,
            bytes: report.bytes,
            at: now_iso(),
            settings: job.settings.clone(),
        };
        // A queued job outlives the open document. Never let a matching
        // frame number in another roll receive the completion or the log.
        if self.imp().roll_root.borrow().as_ref() == Some(&job.roll_root) {
            if self.imp().roll.borrow_mut().as_mut().is_some_and(mark) {
                let store = RollStore::from_parts(job.roll_root.clone(), Roll::new(""));
                if let Err(e) = store.record_export(&record) {
                    self.show_toast(&tr_format!("Could not record the export: {e}", e = e));
                }
                self.refresh_frame_row(job.frame);
                self.schedule_autosave();
            }
        } else if let Ok(mut store) = RollStore::open(&job.roll_root)
            && mark(&mut store.roll)
            && let Err(e) = store.save().and_then(|_| store.record_export(&record))
        {
            self.show_toast(&tr_format!("Could not record the export: {e}", e = e));
        }
        if std::env::var_os("NV_AUTOSCAN").is_some() {
            eprintln!("nv: NV_AUTOSCAN: exported {}", report.path.display());
            self.flush_autosave();
            if let Some(a) = self.application() {
                a.quit()
            }
        }

        if self.imp().prefs.borrow().open_after_export && std::env::var_os("NV_AUTOSCAN").is_none() {
            gtk::FileLauncher::new(Some(&gio::File::for_path(&report.path))).launch(Some(self), None::<&gio::Cancellable>, |r| {
                if let Err(e) = r {
                    eprintln!("nv: could not open the exported picture: {e}");
                }
            });
        }

        let name = report.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        self.show_exported(&report.path, &name);
    }

    fn show_exported(&self, path: &std::path::Path, name: &str) {
        let toast = adw::Toast::new(&tr_format!("Exported {name}", name = name));
        toast.set_use_markup(false);
        toast.set_button_label(Some(tr("Show in Files")));
        toast.set_action_name(Some("win.show-in-files"));
        toast.set_action_target_value(Some(&path.to_string_lossy().to_string().to_variant()));
        self.notify_progress(toast);
    }

    /// Cancel a queued or running export.
    pub(super) fn cancel_export(&self, id: u64) {
        if let Some(q) = self.imp().export_queue.get() {
            q.cancel(id);
        }
    }

    // ── The queue button and its popover ──────────────────────────────────────

    /// The header button that shows exports in progress, like Files' operations.
    pub(super) fn build_queue_button(&self) -> gtk::MenuButton {
        let list = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).css_classes(["boxed-list"]).build();
        let clear = gtk::Button::builder().label(tr("Clear Finished")).action_name("win.clear-finished-exports").css_classes(["flat"]).halign(gtk::Align::End).build();
        let title = gtk::Label::builder().label(tr("Exports")).css_classes(["heading"]).halign(gtk::Align::Start).build();
        let head = gtk::Box::builder().spacing(12).build();
        title.set_hexpand(true);
        head.append(&title);
        head.append(&clear);
        let body =
            gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(8).margin_top(12).margin_bottom(12).margin_start(12).margin_end(12).width_request(320).build();
        body.append(&head);
        let scroll = gtk::ScrolledWindow::builder().child(&list).max_content_height(320).propagate_natural_height(true).hscrollbar_policy(gtk::PolicyType::Never).build();
        body.append(&scroll);
        let popover = gtk::Popover::builder().child(&body).build();

        let btn = gtk::MenuButton::builder().icon_name("document-send-symbolic").tooltip_text(tr("Exports")).popover(&popover).visible(false).build();
        *self.imp().queue_list.borrow_mut() = Some(list);
        btn
    }

    /// Redraw the popover's rows and the button's state from the job list.
    pub(super) fn refresh_queue_ui(&self) {
        let imp = self.imp();
        let (Some(list), Some(btn)) = (imp.queue_list.borrow().clone(), imp.queue_button.borrow().clone()) else { return };
        while let Some(c) = list.first_child() {
            list.remove(&c);
        }
        let jobs = imp.export_jobs.borrow().clone();
        for j in &jobs {
            let row = adw::ActionRow::builder().title(&j.label).build();
            match &j.state {
                JobState::Queued => row.set_subtitle(tr("Waiting…")),
                JobState::Running => {
                    let bar = gtk::ProgressBar::builder().fraction(j.fraction as f64).valign(gtk::Align::Center).width_request(90).build();
                    row.add_suffix(&bar);
                    row.set_subtitle(&format!("{}%", (j.fraction * 100.0).round()));
                }
                JobState::Done(path) => {
                    row.set_use_markup(false);
                    row.set_subtitle(&path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
                    let show = gtk::Button::builder().icon_name("folder-open-symbolic").tooltip_text(tr("Show in Files")).valign(gtk::Align::Center).css_classes(["flat"]).build();
                    show.set_action_name(Some("win.show-in-files"));
                    show.set_action_target_value(Some(&path.to_string_lossy().to_string().to_variant()));
                    row.add_suffix(&show);
                    let sent = match &j.upload {
                        UploadState::No => None,
                        UploadState::Waiting => Some(tr("waiting to upload").to_owned()),
                        UploadState::Sending => Some(tr("uploading to Google Photos…").to_owned()),
                        UploadState::Done(_) => Some(tr("in Google Photos").to_owned()),
                        UploadState::Failed { message, .. } => Some(tr_format!("upload failed: {message}", message = message)),
                    };
                    if let Some(sent) = sent {
                        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                        row.set_subtitle(&format!("{name} · {sent}"));
                    }
                    match &j.upload {
                        UploadState::Sending => row.add_suffix(&gtk::Spinner::builder().spinning(true).valign(gtk::Align::Center).build()),
                        UploadState::Done(Some(url)) => {
                            let open = gtk::Button::builder()
                                .icon_name("web-browser-symbolic")
                                .tooltip_text(tr("Open in Google Photos"))
                                .valign(gtk::Align::Center)
                                .css_classes(["flat"])
                                .build();
                            let url = url.clone();
                            open.connect_clicked(move |b| {
                                let win = b.root().and_downcast::<gtk::Window>();
                                gtk::UriLauncher::new(&url).launch(win.as_ref(), None::<&gio::Cancellable>, |_| {});
                            });
                            row.add_suffix(&open);
                        }
                        UploadState::Failed { sign_in_needed, .. } => {
                            row.add_css_class("error");
                            let again = gtk::Button::builder()
                                .icon_name("view-refresh-symbolic")
                                .tooltip_text(if *sign_in_needed { tr("Sign in to Google Photos") } else { tr("Try the upload again") })
                                .valign(gtk::Align::Center)
                                .css_classes(["flat"])
                                .build();
                            if *sign_in_needed {
                                again.set_action_name(Some("win.google-sign-in"));
                            } else {
                                again.set_action_name(Some("win.retry-upload"));
                                again.set_action_target_value(Some(&j.id.to_variant()));
                            }
                            row.add_suffix(&again);
                        }
                        _ => {}
                    }
                    self.show_immich_status(&row, j);
                }
                JobState::Failed(m) => {
                    row.set_subtitle(m);
                    row.add_css_class("error");
                }
                JobState::Cancelled => row.set_subtitle(tr("Cancelled")),
            }
            if matches!(j.state, JobState::Queued | JobState::Running) {
                let stop = gtk::Button::builder().icon_name("process-stop-symbolic").tooltip_text(tr("Cancel")).valign(gtk::Align::Center).css_classes(["flat"]).build();
                let (weak, id) = (self.downgrade(), j.id);
                stop.connect_clicked(move |_| {
                    if let Some(win) = weak.upgrade() {
                        win.cancel_export(id);
                    }
                });
                row.add_suffix(&stop);
            }
            list.append(&row);
        }

        btn.set_visible(!jobs.is_empty());
        let active = jobs
            .iter()
            .filter(|j| matches!(j.state, JobState::Queued | JobState::Running) || j.upload.active() || j.immich.as_ref().is_some_and(crate::immich::Transfer::active))
            .count();
        btn.set_icon_name(if active > 0 { "emblem-synchronizing-symbolic" } else { "document-send-symbolic" });
        btn.set_tooltip_text(Some(&if active > 0 { tr_format!("{active} export(s) in progress", active = active) } else { tr("Exports").to_owned() }));
        super::chrome::label_icon_buttons(btn.upcast_ref());
        super::chrome::label_icon_buttons(list.upcast_ref());
    }
}
