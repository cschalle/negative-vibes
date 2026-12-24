//! Immich is an optional destination of one explicit export. It has a
//! separate serial queue so a slow server never stalls scanning or local files.
use super::{
    Window,
    export::{JobInfo, JobState},
};
use crate::i18n::tr;
use crate::immich::{self, Destination, State, Transfer};
use adw::prelude::*;
use adw::subclass::prelude::ObjectSubclassIsExt;
use nv_immich::{Error, Photo};

impl Window {
    pub(super) fn immich_destination(&self, metadata: bool, update_duplicates: bool) -> Option<Destination> {
        let session = self.imp().immich_client.borrow();
        let client = session.as_ref()?;
        Some(Destination {
            server: client.root().to_owned(),
            user: client.user.id.clone(),
            album: self.imp().immich_album.borrow().as_ref().map(|a| a.id.clone()),
            metadata,
            update_duplicates,
        })
    }

    pub(super) fn immich_transfer(&self, idx: u32, meta: &nv_export::metadata::Metadata, info: &nv_export::metadata::FrameInfo, destination: Destination) -> Transfer {
        let now = glib::DateTime::now_utc().ok().and_then(|d| d.format_iso8601().ok()).map(|s| s.to_string()).unwrap_or_default();
        let mut photo = Photo { frame_id: self.frame_id(idx).unwrap_or_default(), created: now.clone(), modified: now, ..Default::default() };
        if destination.metadata {
            photo.date_taken = immich::taken_at(&meta.date_taken);
            photo.coordinates = meta.coordinates();
            if let Some(date) = &photo.date_taken {
                photo.created.clone_from(date);
            } else if !info.scan_date.is_empty() {
                photo.created.clone_from(&info.scan_date);
            }
            let title = if meta.title.is_empty() { &info.label } else { &meta.title };
            let mut description = vec![title.as_str(), meta.caption.as_str()];
            if photo.date_taken.is_none() {
                description.push(meta.date_taken.as_str());
            }
            photo.description = description.into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n");
            photo.favourite = self.imp().roll.borrow().as_ref().and_then(|r| r.frame(idx)?.rating).is_some_and(|r| r > 0);
            photo.sidecar = Some(nv_export::metadata::xmp_packet(meta, info));
        }
        Transfer { destination, photo, state: State::Waiting, asset: None, album_done: false }
    }

    pub(super) fn next_immich(&self) {
        let imp = self.imp();
        if imp.immich_sending.get() {
            return;
        }
        let session = imp.immich_client.borrow().clone();
        let next = imp.export_jobs.borrow_mut().iter_mut().find_map(|job| {
            let JobState::Done(path) = &job.state else { return None };
            let transfer = job.immich.as_mut()?;
            if !matches!(transfer.state, State::Waiting) {
                return None;
            }
            let Some(client) = session.as_ref().filter(|c| transfer.destination.matches(c)) else {
                transfer.state = State::Failed(Error::Credentials);
                return None;
            };
            transfer.state = State::Sending;
            Some((job.id, path.clone(), transfer.clone(), client.clone()))
        });
        self.refresh_queue_ui();
        let Some((id, path, transfer, client)) = next else { return };
        imp.immich_sending.set(true);
        let weak = self.downgrade();
        glib::MainContext::default().spawn_local(async move {
            let result = gio::spawn_blocking(move || transfer.run(&client, &path)).await;
            let Some(win) = weak.upgrade() else { return };
            win.imp().immich_sending.set(false);
            let mut failure = None;
            if let Some(target) = win.imp().export_jobs.borrow_mut().iter_mut().find(|j| j.id == id).and_then(|j| j.immich.as_mut()) {
                match result {
                    Ok(t) => *target = t,
                    Err(_) => target.state = State::Failed(Error::Network),
                }
                if let State::Failed(error) = target.state {
                    failure = Some(error);
                }
            }
            if let Some(error) = failure {
                let reason = immich::message(error);
                win.show_toast(&tr_format!("Local file saved. Immich: {reason}", reason = reason));
            } else if !win.imp().export_jobs.borrow().iter().any(|j| j.immich.as_ref().is_some_and(Transfer::active)) {
                win.show_toast(tr("Immich upload finished"));
            }
            win.next_immich();
        });
    }

    pub(super) fn show_immich_status(&self, row: &adw::ActionRow, job: &JobInfo) {
        let Some(transfer) = &job.immich else { return };
        let status = match transfer.state {
            State::Waiting => tr("Waiting for Immich").to_owned(),
            State::Sending => {
                row.add_suffix(&gtk::Spinner::builder().spinning(true).valign(gtk::Align::Center).build());
                tr("Sending to Immich…").to_owned()
            }
            State::Done { duplicate: true } => tr("Already in Immich").to_owned(),
            State::Done { duplicate: false } => tr("In Immich").to_owned(),
            State::Failed(error) => {
                let again =
                    gtk::Button::builder().icon_name("view-refresh-symbolic").tooltip_text(tr("Retry Immich upload")).css_classes(["flat"]).valign(gtk::Align::Center).build();
                let (weak, id) = (self.downgrade(), job.id);
                again.connect_clicked(move |_| {
                    let Some(win) = weak.upgrade() else { return };
                    let ready = win.imp().export_jobs.borrow_mut().iter_mut().find(|j| j.id == id).and_then(|j| j.immich.as_mut()).is_some_and(|t| {
                        if !win.imp().immich_client.borrow().as_ref().is_some_and(|c| t.destination.matches(c)) {
                            return false;
                        }
                        t.state = State::Waiting;
                        true
                    });
                    if ready {
                        win.next_immich();
                    } else {
                        win.open_immich(win.upcast_ref(), None);
                    }
                });
                row.add_suffix(&again);
                row.add_css_class("error");
                let reason = immich::message(error);
                if transfer.asset.is_some() { tr_format!("In Immich, details pending: {reason}", reason = reason) } else { tr_format!("Immich: {reason}", reason = reason) }
            }
        };
        let current = row.subtitle().unwrap_or_default();
        row.set_subtitle(&format!("{current} · {status}"));
    }
}
