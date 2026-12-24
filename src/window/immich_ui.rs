//! Immich sign-in and album picker. Only explicit user gestures establish a
//! connection. All HTTP and keyring operations happen outside the GTK thread.
use super::Window;
use crate::i18n::tr;
use crate::immich;
use adw::prelude::*;
use adw::subclass::prelude::ObjectSubclassIsExt;
use nv_immich::{Album, Client, Error, SignIn};

fn button(label: &str) -> gtk::Button {
    gtk::Button::builder().label(label).halign(gtk::Align::Center).css_classes(["pill"]).build()
}

fn page(dialog: &adw::Window, status: &str) -> (adw::PreferencesPage, gtk::Label) {
    let view = adw::ToolbarView::new();
    view.add_top_bar(&adw::HeaderBar::new());
    let content = adw::PreferencesPage::new();
    let message = gtk::Label::builder().wrap(true).xalign(0.0).label(status).margin_start(16).margin_end(16).margin_bottom(8).build();
    message.set_visible(!status.is_empty());
    message.connect_label_notify(|label| label.set_visible(!label.label().is_empty()));
    view.set_content(Some(&content));
    view.add_bottom_bar(&message);
    dialog.set_content(Some(&view));
    (content, message)
}

impl Window {
    pub(super) fn immich_summary(&self) -> String {
        match self.imp().immich_client.borrow().as_ref() {
            None => tr("Connect to your server and choose an album").to_owned(),
            Some(client) => {
                let name = self.imp().immich_album.borrow().as_ref().map(|a| a.album_name.clone()).unwrap_or_else(|| tr("Library only").to_owned());
                format!("{} · {name}", client.user.email)
            }
        }
    }

    pub(super) fn open_immich(&self, parent: &gtk::Window, summary: Option<&adw::ActionRow>) {
        let dialog = adw::Window::builder().title("Immich").transient_for(parent).modal(true).default_width(520).default_height(655).build();
        if let Some(summary) = summary {
            let (weak, row) = (self.downgrade(), summary.downgrade());
            dialog.connect_close_request(move |_| {
                if let (Some(win), Some(row)) = (weak.upgrade(), row.upgrade()) {
                    row.set_subtitle(&win.immich_summary());
                }
                glib::Propagation::Proceed
            });
        }
        let client = self.imp().immich_client.borrow().clone();
        if let Some(client) = client {
            self.immich_albums(&dialog, client, "");
        } else {
            self.immich_login(&dialog, "");
        }
        super::chrome::present_labelled(&dialog);
    }

    fn immich_login(&self, dialog: &adw::Window, feedback: &str) {
        let (page, status) = page(dialog, feedback);
        let account = adw::PreferencesGroup::builder()
            .title(tr("Connect to Immich"))
            .description(tr("Enter your server address, for example https://photos.example.org. Your password is never saved."))
            .build();
        let server = adw::EntryRow::builder().title(tr("Server URL")).text(&self.imp().prefs.borrow().immich_server).input_purpose(gtk::InputPurpose::Url).build();
        let method = adw::ComboRow::builder()
            .title(tr("Sign-in method"))
            .model(&gtk::StringList::new(&[tr("API key"), tr("Email and password"), tr("Access token"), tr("Saved sign-in")]))
            .build();
        let email = adw::EntryRow::builder().title(tr("Email")).input_purpose(gtk::InputPurpose::Email).visible(false).build();
        let password = adw::PasswordEntryRow::builder().title(tr("API key")).build();
        let save = adw::SwitchRow::builder().title(tr("Remember this sign-in")).subtitle(tr("Keep the API key or session token in the system keyring.")).build();
        let insecure = adw::SwitchRow::builder()
            .title(tr("Allow an unencrypted connection"))
            .subtitle(tr("HTTP exposes credentials and photos to the network. Use HTTPS whenever possible."))
            .build();
        insecure.set_visible(server.text().trim().to_ascii_lowercase().starts_with("http:"));
        {
            let warning = insecure.clone();
            server.connect_changed(move |row| {
                warning.set_active(false);
                warning.set_visible(row.text().trim().to_ascii_lowercase().starts_with("http:"));
            });
            let (email, password, save) = (email.clone(), password.clone(), save.clone());
            method.connect_selected_notify(move |row| {
                let kind = row.selected();
                email.set_visible(kind == 1);
                password.set_title(match kind {
                    1 => tr("Password"),
                    2 => tr("Access token"),
                    _ => tr("API key"),
                });
                password.set_text("");
                password.set_visible(kind != 3);
                save.set_visible(kind != 3);
            });
        }
        account.add(&server);
        account.add(&method);
        account.add(&email);
        account.add(&password);
        account.add(&save);
        account.add(&insecure);
        page.add(&account);
        let connect = button(tr("Connect"));
        connect.add_css_class("suggested-action");
        let actions = adw::PreferencesGroup::new();
        actions.add(&connect);
        page.add(&actions);
        let (weak, d) = (self.downgrade(), dialog.downgrade());
        connect.connect_clicked(move |b| {
            let url = server.text().trim().to_owned();
            let Ok(root) = nv_immich::api_root(&url) else {
                status.set_label(&immich::message(Error::Address));
                return;
            };
            if root.starts_with("http:") && !insecure.is_active() {
                status.set_label(tr("Use HTTPS or explicitly allow HTTP for this server."));
                return;
            }
            let secret = password.text().to_string();
            let credentials = match method.selected() {
                1 => Some(SignIn::Password { email: email.text().to_string(), password: secret }),
                2 => Some(SignIn::Bearer(secret)),
                3 => None,
                _ => Some(SignIn::ApiKey(secret)),
            };
            password.set_text("");
            let remember = save.is_active();
            let (weak, d, status, b, account) = (weak.clone(), d.clone(), status.clone(), b.downgrade(), account.clone());
            account.set_sensitive(false);
            b.upgrade().unwrap().set_sensitive(false);
            status.set_label(tr("Connecting to Immich…"));
            glib::MainContext::default().spawn_local(async move {
                let result = gio::spawn_blocking(move || immich::sign_in(&root, credentials, remember)).await;
                let (Some(win), Some(dialog), Some(b)) = (weak.upgrade(), d.upgrade(), b.upgrade()) else { return };
                account.set_sensitive(true);
                b.set_sensitive(true);
                match result.unwrap_or(Err(Error::Network)) {
                    Ok((client, saved)) => {
                        win.imp().prefs.borrow_mut().immich_server = client.root().to_owned();
                        let prefs_saved = win.imp().prefs.borrow().save().is_ok();
                        win.imp().immich_client.replace(Some(client.clone()));
                        win.imp().immich_album.take();
                        let notice = if remember && !saved {
                            tr("The keyring is unavailable. Signed in for this session only.")
                        } else if !prefs_saved {
                            tr("Could not save the server address.")
                        } else {
                            ""
                        };
                        win.immich_albums(&dialog, client, notice);
                    }
                    Err(e) => status.set_label(&immich::message(e)),
                }
            });
        });
    }

    fn immich_albums(&self, dialog: &adw::Window, client: Client, notice: &str) {
        let (page, status) = page(dialog, notice);
        let group = adw::PreferencesGroup::builder().title(tr("Immich account")).build();
        let account = adw::ActionRow::builder().use_markup(false).title(&client.user.email).subtitle(client.root()).build();
        let disconnect = gtk::Button::builder().label(tr("Disconnect")).valign(gtk::Align::Center).build();
        account.add_suffix(&disconnect);
        group.add(&account);
        page.add(&group);
        let albums = adw::PreferencesGroup::builder()
            .title(tr("Destination"))
            .description(tr("Choose an album for this roll. Photos are sent only when you enable Immich in Export."))
            .build();
        let refresh = gtk::Button::builder().icon_name("view-refresh-symbolic").tooltip_text(tr("Refresh albums")).css_classes(["flat"]).build();
        albums.set_header_suffix(Some(&refresh));
        let picker = adw::ComboRow::builder().title(tr("Album")).model(&gtk::StringList::new(&[tr("Loading albums…")])).sensitive(false).build();
        albums.add(&picker);
        page.add(&albums);
        let edit = adw::PreferencesGroup::builder().title(tr("Manage albums")).build();
        let name = adw::EntryRow::builder().title(tr("Album name")).text(self.roll_name()).build();
        let description = adw::EntryRow::builder().title(tr("Description")).build();
        let create = gtk::Button::builder().label(tr("Create album")).hexpand(true).build();
        let update = gtk::Button::builder().label(tr("Save changes")).hexpand(true).sensitive(false).build();
        let buttons = gtk::Box::builder().spacing(8).margin_top(6).build();
        buttons.append(&create);
        buttons.append(&update);
        edit.add(&name);
        edit.add(&description);
        edit.add(&buttons);
        page.add(&edit);
        let done = button(tr("Done"));
        done.add_css_class("suggested-action");
        let close = adw::PreferencesGroup::new();
        close.add(&done);
        page.add(&close);
        let d = dialog.downgrade();
        done.connect_clicked(move |_| {
            if let Some(d) = d.upgrade() {
                d.close();
            }
        });
        {
            let (weak, d) = (self.downgrade(), dialog.downgrade());
            let client = client.clone();
            refresh.connect_clicked(move |_| {
                if let (Some(win), Some(dialog)) = (weak.upgrade(), d.upgrade()) {
                    win.immich_albums(&dialog, client.clone(), "");
                }
            });
        }
        {
            let (weak, d, status) = (self.downgrade(), dialog.downgrade(), status.clone());
            let root = client.root().to_owned();
            disconnect.connect_clicked(move |b| {
                let Some(win) = weak.upgrade() else { return };
                if win.imp().immich_sending.get() {
                    status.set_label(tr("Wait for the upload to finish before disconnecting."));
                    return;
                }
                b.set_sensitive(false);
                win.imp().immich_client.take();
                win.imp().immich_album.take();
                let (root, weak, d) = (root.clone(), weak.clone(), d.clone());
                glib::MainContext::default().spawn_local(async move {
                    let removed = gio::spawn_blocking(move || immich::forget(&root)).await.unwrap_or(false);
                    if let (Some(win), Some(dialog)) = (weak.upgrade(), d.upgrade()) {
                        win.immich_login(&dialog, if removed { tr("Disconnected") } else { tr("Disconnected. Could not clear the system keyring.") });
                    }
                });
            });
        }
        for (button, existing) in [(&create, false), (&update, true)] {
            let (weak, d, status, name, description, client) = (self.downgrade(), dialog.downgrade(), status.clone(), name.clone(), description.clone(), client.clone());
            let (edit, albums, disconnect) = (edit.downgrade(), albums.downgrade(), disconnect.downgrade());
            button.connect_clicked(move |_| {
                let Some(win) = weak.upgrade() else { return };
                let (Some(edit), Some(albums), Some(disconnect)) = (edit.upgrade(), albums.upgrade(), disconnect.upgrade()) else { return };
                let id = if existing {
                    let Some(id) = win.imp().immich_album.borrow().as_ref().map(|a| a.id.clone()) else { return };
                    Some(id)
                } else {
                    None
                };
                let title = name.text().trim().to_owned();
                if title.is_empty() {
                    status.set_label(tr("Enter an album name."));
                    return;
                }
                let desc = description.text().to_string();
                let (weak, d, status, client) = (weak.clone(), d.clone(), status.clone(), client.clone());
                edit.set_sensitive(false);
                albums.set_sensitive(false);
                disconnect.set_sensitive(false);
                status.set_label(tr("Saving album…"));
                glib::MainContext::default().spawn_local(async move {
                    let api = client.clone();
                    let result = gio::spawn_blocking(move || api.save_album(id.as_deref(), &title, &desc)).await;
                    let (Some(win), Some(dialog)) = (weak.upgrade(), d.upgrade()) else { return };
                    edit.set_sensitive(true);
                    albums.set_sensitive(true);
                    disconnect.set_sensitive(true);
                    match result.unwrap_or(Err(Error::Network)) {
                        Ok(album) => {
                            win.imp().immich_album.replace(Some(album));
                            win.immich_albums(&dialog, client, tr("Album saved"));
                        }
                        Err(e) => status.set_label(&immich::message(e)),
                    }
                });
            });
        }
        let (weak, picker, update) = (self.downgrade(), picker.downgrade(), update.downgrade());
        glib::MainContext::default().spawn_local(async move {
            let result = gio::spawn_blocking(move || client.albums()).await;
            let (Some(win), Some(picker), Some(update)) = (weak.upgrade(), picker.upgrade(), update.upgrade()) else { return };
            let available = result.unwrap_or(Err(Error::Network)).unwrap_or_else(|e| {
                status.set_label(&immich::message(e));
                Vec::new()
            });
            let choice = win.imp().immich_album.borrow().as_ref().and_then(|a| available.iter().position(|v| v.id == a.id)).map_or(0, |i| i + 1);
            let labels: Vec<_> = std::iter::once(tr("Library only").to_owned()).chain(available.iter().map(|a| format!("{} ({})", a.album_name, a.asset_count))).collect();
            picker.set_model(Some(&gtk::StringList::new(&labels.iter().map(String::as_str).collect::<Vec<_>>())));
            picker.set_selected(choice as u32);
            picker.set_sensitive(true);
            let on_change = move |picker: &adw::ComboRow| {
                let Some(win) = weak.upgrade() else { return };
                let album: Option<Album> = (picker.selected() as usize).checked_sub(1).and_then(|i| available.get(i)).cloned();
                update.set_sensitive(album.is_some());
                if let Some(a) = &album {
                    name.set_text(&a.album_name);
                    description.set_text(&a.description);
                } else {
                    name.set_text(&win.roll_name());
                    description.set_text("");
                }
                win.imp().immich_album.replace(album);
            };
            on_change(&picker);
            picker.connect_selected_notify(on_change);
        });
    }
}
