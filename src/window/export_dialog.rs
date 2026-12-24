//! The Export dialog (Ctrl+E): every export setting in one place, with a
//! preview of the file name, and Export for the selected frame or all
//! scanned frames.

use crate::i18n::tr;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use adw::subclass::prelude::ObjectSubclassIsExt;
use nv_export::{ColourSpace, Compression, ExportFormat, ExportSettings, OutputSize};

use super::Window;

const FORMATS: [ExportFormat; 4] = [ExportFormat::Tiff, ExportFormat::Jpeg, ExportFormat::Png, ExportFormat::Dng];
const COMPRESSIONS: [Compression; 3] = [Compression::None, Compression::Lzw, Compression::Deflate];
const SPACES: [ColourSpace; 2] = [ColourSpace::Srgb, ColourSpace::AdobeRgb];

fn combo(title: &str, items: &[&str], selected: usize) -> adw::ComboRow {
    let row = adw::ComboRow::builder().title(title).model(&gtk::StringList::new(items)).build();
    row.set_selected(selected as u32);
    row
}

impl Window {
    fn dust_pair_methods(&self, selected: Option<&[u32]>) -> Result<String, &'static str> {
        let roll = self.imp().roll.borrow();
        let Some(roll) = roll.as_ref() else { return Err(tr("No frame has been scanned yet")) };
        let mut methods = Vec::new();
        for frame in roll.frames.iter().filter(|f| selected.is_none_or(|indices| indices.contains(&f.index))) {
            let Some(raw) = &frame.raw else { continue };
            let p = self.effective_params(frame.index);
            let method = match p.dust.method {
                nv_process::DustMethod::Software => tr("Software"),
                nv_process::DustMethod::Infrared if p.image_type.supports_infrared() && raw.has_ir => tr("Infrared"),
                _ => return Err(tr("Infrared masks require colour negatives scanned with infrared. For other frames, choose Software in Detail.")),
            };
            if !methods.contains(&method) {
                methods.push(method);
            }
        }
        Ok(methods.join(" / "))
    }

    pub(super) fn open_export_dialog(&self) {
        let current = self.export_settings();
        let selected = self.selected();
        let selection = self.selected_indices();

        let preset_names: Vec<&str> = std::iter::once(tr("Custom")).chain(ExportSettings::presets().iter().map(|(n, _)| tr(n))).collect();
        let preset = combo(tr("Preset"), &preset_names, 0);
        let pair = adw::SwitchRow::builder()
            .title(tr("Photo and dust mask"))
            .subtitle(tr("Local only. Save a full-size 16-bit TIFF without dust removal and a PNG mask. White marks dust."))
            .build();
        let format = combo(tr("Format"), &["TIFF", "JPEG", "PNG", tr("DNG (the raw scan)")], FORMATS.iter().position(|f| *f == current.format).unwrap_or(0));
        let depth = combo(tr("Bit Depth"), &[tr("8 bit"), tr("16 bit")], usize::from(current.bit_depth == 16));
        let compression = combo(tr("Compression"), &[tr("None"), "LZW", "Deflate"], COMPRESSIONS.iter().position(|c| *c == current.compression).unwrap_or(0));
        let quality = adw::SpinRow::builder().title(tr("Quality")).adjustment(&gtk::Adjustment::new(current.jpeg_quality as f64, 1.0, 100.0, 1.0, 10.0, 0.0)).build();
        let space = combo(tr("Colour Space"), &["sRGB", "Adobe RGB (1998)"], SPACES.iter().position(|c| *c == current.colour_space).unwrap_or(0));
        // Size: the named sizes, then a custom long edge or percentage.
        let presets = OutputSize::presets();
        let mut size_names: Vec<&str> = presets.iter().map(|(n, _)| tr(n)).collect();
        size_names.extend([tr("Long edge…"), tr("Percent…")]);
        let size_idx = |s: OutputSize| match presets.iter().position(|(_, p)| *p == s) {
            Some(i) => i,
            None => match s {
                OutputSize::Percent { .. } => presets.len() + 1,
                _ => presets.len(),
            },
        };
        let size = combo(tr("Size"), &size_names, size_idx(current.size));
        let size_value = adw::SpinRow::builder()
            .title(tr("Pixels"))
            .adjustment(&gtk::Adjustment::new(
                match current.size {
                    OutputSize::LongEdge { pixels } => pixels as f64,
                    OutputSize::Percent { percent } => percent as f64,
                    _ => 2048.0,
                },
                1.0,
                100000.0,
                1.0,
                100.0,
                0.0,
            ))
            .build();
        let grey = adw::SwitchRow::builder().title(tr("Grey Output")).subtitle(tr("One grey channel, for black and white film")).active(current.grey).build();
        let embed = adw::SwitchRow::builder().title(tr("Embed Colour Profile")).active(current.embed_profile).build();
        let template = adw::EntryRow::builder().title(tr("File Name")).text(&current.template).build();
        let preview = adw::ActionRow::builder().use_markup(false).title(tr("Example")).subtitle("").build();
        preview.add_css_class("property");
        let embed_meta = adw::SwitchRow::builder()
            .title(tr("Embed Metadata"))
            .subtitle(tr("The author, caption and film details from Metadata (Ctrl+I)"))
            .active(current.embed_metadata)
            .build();
        let after_scan = adw::SwitchRow::builder().title(tr("Export After Each Scan")).active(current.after_scan).build();
        let google_sub = if self.google_signed_in() {
            tr("Signed in. Every picture you export is added to your library")
        } else {
            tr("Sign in under Preferences, or when asked, to turn this on")
        };
        let google = adw::SwitchRow::builder().title(tr("Send to Google Photos")).subtitle(google_sub).active(current.google_photos).build();
        let google_album = adw::SwitchRow::builder().title(tr("Put Pictures in an Album")).subtitle(tr("Named after the roll, or as below")).active(current.google_album).build();
        let google_album_name = adw::EntryRow::builder().title(tr("Album Name ({roll} is the roll's name)")).text(&current.google_album_name).build();
        // One switch for "scan, and it is in my library": both of the two that make that happen.
        let google_auto = adw::SwitchRow::builder()
            .title(tr("Send Each New Scan"))
            .subtitle(tr("Export and send every scan as soon as it is saved. Turns on Send to Google Photos and Export After Each Scan"))
            .active(current.google_photos && current.after_scan)
            .build();
        // Export acts on the selected frame, which has to be scanned; when it is not (a new
        // frame that has only been previewed), the scanned ones are the useful default.
        let (selected_scanned, scanned_count) = {
            let roll = self.imp().roll.borrow();
            let scanned = |i: u32| roll.as_ref().and_then(|r| r.frame(i)).is_some_and(|f| f.raw.is_some());
            (!selection.is_empty() && selection.iter().copied().all(scanned), roll.as_ref().map_or(0, |r| r.frames.iter().filter(|f| f.raw.is_some()).count()))
        };
        let frames = combo(tr("Frames"), &[tr("Selected Frames"), tr("All Scanned Frames")], usize::from(!selected_scanned && scanned_count > 0));

        let folder: Rc<RefCell<Option<std::path::PathBuf>>> = Rc::new(RefCell::new(current.folder.clone()));
        let folder_row = adw::ActionRow::builder().title(tr("Folder")).build();
        let choose = gtk::Button::builder().label(tr("Choose…")).valign(gtk::Align::Center).build();
        let default_btn = gtk::Button::builder().label(tr("Default")).valign(gtk::Align::Center).css_classes(["flat"]).tooltip_text(tr("Use ~/Pictures/Scans/<roll>")).build();
        folder_row.add_suffix(&default_btn);
        folder_row.add_suffix(&choose);

        // The dialog's widgets as an ExportSettings.
        let read = {
            let (format, depth, compression, quality, space, grey, embed, template, after_scan, folder, size, size_value, embed_meta, google, google_album, google_album_name) = (
                format.clone(),
                depth.clone(),
                compression.clone(),
                quality.clone(),
                space.clone(),
                grey.clone(),
                embed.clone(),
                template.clone(),
                after_scan.clone(),
                folder.clone(),
                size.clone(),
                size_value.clone(),
                embed_meta.clone(),
                google.clone(),
                google_album.clone(),
                google_album_name.clone(),
            );
            let metadata = current.metadata.clone();
            Rc::new(move || ExportSettings {
                format: FORMATS[(format.selected() as usize).min(3)],
                bit_depth: if depth.selected() == 1 { 16 } else { 8 },
                compression: COMPRESSIONS[(compression.selected() as usize).min(2)],
                jpeg_quality: quality.value() as u8,
                colour_space: SPACES[(space.selected() as usize).min(1)],
                size: {
                    let n = OutputSize::presets().len();
                    match size.selected() as usize {
                        i if i < n => OutputSize::presets()[i].1,
                        i if i == n => OutputSize::LongEdge { pixels: size_value.value() as u32 },
                        _ => OutputSize::Percent { percent: size_value.value() as f32 },
                    }
                },
                grey: grey.is_active(),
                embed_profile: embed.is_active(),
                folder: folder.borrow().clone(),
                template: template.text().to_string(),
                after_scan: after_scan.is_active(),
                metadata: metadata.clone(),
                embed_metadata: embed_meta.is_active(),
                google_photos: google.is_active(),
                google_album: google_album.is_active(),
                google_album_name: google_album_name.text().trim().to_string(),
            })
        };

        // What applies to what, and the example name.
        let refresh = {
            let pair = pair.downgrade();
            let (win, read, depth, compression, quality, preview, folder_row, folder, size, size_value, space, grey, embed, google_album, google_album_name) = (
                self.downgrade(),
                read.clone(),
                depth.clone(),
                compression.clone(),
                quality.clone(),
                preview.clone(),
                folder_row.clone(),
                folder.clone(),
                size.clone(),
                size_value.clone(),
                space.clone(),
                grey.clone(),
                embed.clone(),
                google_album.clone(),
                google_album_name.clone(),
            );
            Rc::new(move || {
                let Some(win) = win.upgrade() else { return };
                let s = read();
                let jpeg = s.format == ExportFormat::Jpeg;
                // A DNG is the scan as it came off the scanner: nothing below applies to it.
                let dng = s.format == ExportFormat::Dng;
                for w in [size.upcast_ref::<gtk::Widget>(), space.upcast_ref(), grey.upcast_ref(), embed.upcast_ref()] {
                    w.set_sensitive(!dng);
                }
                depth.set_sensitive(!jpeg && !dng);
                if jpeg {
                    depth.set_selected(0);
                }
                compression.set_sensitive(s.format == ExportFormat::Tiff);
                google_album.set_sensitive(s.google_photos);
                google_album_name.set_sensitive(s.google_photos && s.google_album);
                size_value.set_sensitive(!dng);
                quality.set_sensitive(jpeg);
                let n = OutputSize::presets().len();
                let custom = size.selected() as usize >= n;
                size_value.set_visible(custom);
                size_value.set_title(if size.selected() as usize == n { tr("Long Edge (px)") } else { tr("Percent") });
                let example_frame = selected.or_else(|| win.imp().roll.borrow().as_ref().and_then(|r| r.frames.first().map(|f| f.index))).unwrap_or(1);
                match win.export_stem(example_frame, &s.template) {
                    Ok(stem) => {
                        preview.remove_css_class("error");
                        if pair.upgrade().is_some_and(|p| p.is_active()) {
                            preview.set_subtitle(&format!("{stem}-dust/\n{stem}.tif + {stem}-dust-mask.png"));
                        } else {
                            preview.set_subtitle(&format!("{stem}.{}", s.format.extension()));
                        }
                    }
                    Err(e) => {
                        preview.add_css_class("error");
                        preview.set_subtitle(&e.to_string());
                    }
                }
                let shown = win.export_folder(&s);
                folder_row.set_subtitle(&format!("{}{}", glib::markup_escape_text(&shown.display().to_string()), if folder.borrow().is_none() { tr(" (default)") } else { "" }));
            })
        };
        refresh();

        {
            let refresh = refresh.clone();
            pair.connect_active_notify(move |_| refresh());
        }
        {
            let again = refresh.clone();
            google_album.connect_active_notify(move |_| again());
            let refresh = refresh.clone();
            google.connect_active_notify(move |_| refresh());
        }
        for row in [&format, &depth, &compression, &space, &size] {
            let refresh = refresh.clone();
            row.connect_selected_notify(move |_| refresh());
        }
        {
            let refresh = refresh.clone();
            template.connect_changed(move |_| refresh());
        }
        {
            let refresh = refresh.clone();
            size_value.connect_value_notify(move |_| refresh());
        }

        // A preset fills in the format, depth, compression, quality and colour; the folder and name stay.
        {
            let (format, depth, compression, quality, space, size, size_value, google, after_scan) =
                (format.clone(), depth.clone(), compression.clone(), quality.clone(), space.clone(), size.clone(), size_value.clone(), google.clone(), after_scan.clone());
            let refresh = refresh.clone();
            preset.connect_selected_notify(move |row| {
                let Some((_, p)) = (row.selected() as usize).checked_sub(1).and_then(|i| ExportSettings::presets().into_iter().nth(i)) else { return };
                format.set_selected(FORMATS.iter().position(|f| *f == p.format).unwrap_or(0) as u32);
                depth.set_selected(u32::from(p.bit_depth == 16));
                compression.set_selected(COMPRESSIONS.iter().position(|c| *c == p.compression).unwrap_or(0) as u32);
                quality.set_value(p.jpeg_quality as f64);
                space.set_selected(SPACES.iter().position(|c| *c == p.colour_space).unwrap_or(0) as u32);
                match OutputSize::presets().iter().position(|(_, o)| *o == p.size) {
                    Some(i) => size.set_selected(i as u32),
                    None => match p.size {
                        OutputSize::LongEdge { pixels } => {
                            size.set_selected(OutputSize::presets().len() as u32);
                            size_value.set_value(pixels as f64);
                        }
                        OutputSize::Percent { percent } => {
                            size.set_selected(OutputSize::presets().len() as u32 + 1);
                            size_value.set_value(percent as f64);
                        }
                        _ => {}
                    },
                }
                google.set_active(p.google_photos);
                // The Google Photos preset is for sending as you scan.
                if p.google_photos {
                    after_scan.set_active(true);
                }
                refresh();
            });
        }

        let dialog = adw::Window::builder().transient_for(self).modal(true).title(tr("Export")).default_width(480).default_height(720).build();

        {
            let (folder, refresh, dialog) = (folder.clone(), refresh.clone(), dialog.clone());
            choose.connect_clicked(move |_| {
                let (folder, refresh) = (folder.clone(), refresh.clone());
                gtk::FileDialog::builder().title(tr("Export Folder")).modal(true).build().select_folder(Some(&dialog), None::<&gio::Cancellable>, move |r| {
                    if let Some(path) = r.ok().and_then(|f| f.path()) {
                        *folder.borrow_mut() = Some(path);
                        refresh();
                    }
                });
            });
        }
        {
            let (folder, refresh) = (folder.clone(), refresh.clone());
            default_btn.connect_clicked(move |_| {
                *folder.borrow_mut() = None;
                refresh();
            });
        }

        {
            let syncing = Rc::new(Cell::new(false));
            {
                let (google, after_scan, syncing) = (google.clone(), after_scan.clone(), syncing.clone());
                google_auto.connect_active_notify(move |row| {
                    if syncing.replace(true) {
                        return;
                    }
                    if row.is_active() {
                        google.set_active(true);
                        after_scan.set_active(true);
                    } else {
                        after_scan.set_active(false);
                    }
                    syncing.set(false);
                });
            }
            for real in [&google, &after_scan] {
                let (google, after_scan, google_auto, syncing) = (google.clone(), after_scan.clone(), google_auto.clone(), syncing.clone());
                real.connect_active_notify(move |_| {
                    if syncing.replace(true) {
                        return;
                    }
                    google_auto.set_active(google.is_active() && after_scan.is_active());
                    syncing.set(false);
                });
            }
        }

        let g_immich = adw::PreferencesGroup::builder().title("Immich").description(tr("Only for this export. The local file is always kept.")).build();
        let immich = adw::SwitchRow::builder().title(tr("Send this export to Immich")).build();
        let configure = adw::ActionRow::builder().use_markup(false).title(tr("Account and album…")).subtitle(self.immich_summary()).activatable(true).build();
        configure.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
        let replace = adw::SwitchRow::builder().title(tr("Update metadata on duplicates")).subtitle(tr("By default existing photos keep their metadata.")).sensitive(false).build();
        let edit_meta = adw::ActionRow::builder().title(tr("Edit metadata…")).subtitle(tr("Location, date, scanner and description")).activatable(true).build();
        edit_meta.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
        {
            let (weak, d) = (self.downgrade(), dialog.downgrade());
            configure.connect_activated(move |row| {
                if let (Some(win), Some(d)) = (weak.upgrade(), d.upgrade()) {
                    win.open_immich(d.upcast_ref(), Some(row));
                }
            });
            let (weak, d) = (self.downgrade(), dialog.downgrade());
            edit_meta.connect_activated(move |_| {
                if let (Some(win), Some(d)) = (weak.upgrade(), d.upgrade()) {
                    win.metadata_for(d.upcast_ref(), false);
                }
            });
        }
        {
            let (update_row, meta) = (replace.clone(), embed_meta.clone());
            immich.connect_active_notify(move |s| update_row.set_sensitive(s.is_active() && meta.is_active()));
            let (send, update) = (immich.downgrade(), replace.clone());
            embed_meta.connect_active_notify(move |m| update.set_sensitive(m.is_active() && send.upgrade().is_some_and(|s| s.is_active())));
        }
        g_immich.add(&configure);
        g_immich.add(&immich);
        g_immich.add(&replace);
        let page = adw::PreferencesPage::new();
        let g = |title: &str| adw::PreferencesGroup::builder().title(title).build();
        let (g_preset, g_format, g_colour, g_files, g_google, g_which) = (g(""), g(tr("Format")), g(tr("Colour")), g(tr("Files")), g(tr("Google Photos")), g(""));
        g_preset.add(&pair);
        g_preset.add(&preset);
        for r in [&format, &depth, &compression] {
            g_format.add(r);
        }
        g_format.add(&quality);
        g_format.add(&size);
        g_format.add(&size_value);
        for w in [space.upcast_ref::<gtk::Widget>(), grey.upcast_ref(), embed.upcast_ref()] {
            g_colour.add(w);
        }
        g_files.add(&folder_row);
        g_files.add(&template);
        g_files.add(&preview);
        g_files.add(&embed_meta);
        let omit_location = adw::SwitchRow::builder()
            .title(tr("Hide all locations for this export"))
            .subtitle(tr("Remove place names and GPS from these files and the Immich upload. Saved places stay in the roll."))
            .build();
        embed_meta.bind_property("active", &omit_location, "sensitive").sync_create().build();
        g_files.add(&omit_location);
        g_files.add(&after_scan);
        g_files.add(&edit_meta);
        g_google.add(&google);
        g_google.add(&google_album);
        g_google.add(&google_album_name);
        g_google.add(&google_auto);
        g_which.add(&frames);
        for w in [
            preset.upcast_ref::<gtk::Widget>(),
            g_format.upcast_ref(),
            g_colour.upcast_ref(),
            embed_meta.upcast_ref(),
            omit_location.upcast_ref(),
            after_scan.upcast_ref(),
            edit_meta.upcast_ref(),
            g_google.upcast_ref(),
            g_immich.upcast_ref(),
        ] {
            pair.bind_property("active", w, "visible").invert_boolean().sync_create().build();
        }
        for grp in [&g_preset, &g_format, &g_colour, &g_files, &g_immich, &g_google, &g_which] {
            page.add(grp);
        }

        let cancel = gtk::Button::builder().label(tr("Cancel")).build();
        let export = gtk::Button::builder().label(tr("Export")).css_classes(["suggested-action"]).build();
        let header = adw::HeaderBar::builder().show_end_title_buttons(false).show_start_title_buttons(false).build();
        header.pack_start(&cancel);
        header.pack_end(&export);
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.set_content(Some(&page));
        dialog.set_content(Some(&toolbar));

        {
            let (frames_row, export, pair_row, weak, chosen) = (frames.clone(), export.clone(), pair.downgrade(), self.downgrade(), selection.clone());
            let check = Rc::new(move || {
                let (Some(win), Some(pair)) = (weak.upgrade(), pair_row.upgrade()) else { return };
                let (frames, all) = (&frames_row, frames_row.selected() == 1);
                let (ok, why) = if all {
                    (scanned_count > 0, tr("No frame has been scanned yet"))
                } else if selected.is_none() {
                    (false, tr("No frame is selected"))
                } else {
                    (selected_scanned, tr("Scan every selected frame or choose all scanned frames"))
                };
                if ok && pair.is_active() {
                    let methods = win.dust_pair_methods((!all).then_some(&chosen));
                    export.set_sensitive(methods.is_ok());
                    frames.set_subtitle(&methods.unwrap_or_else(str::to_owned));
                } else {
                    export.set_sensitive(ok);
                    frames.set_subtitle(if ok { "" } else { why });
                }
            });
            check();
            let again = check.clone();
            pair.connect_active_notify(move |_| again());
            frames.connect_selected_notify(move |_| check());
        }
        {
            let dialog = dialog.clone();
            cancel.connect_clicked(move |_| dialog.close());
        }
        {
            let (weak, dialog, read, frames) = (self.downgrade(), dialog.clone(), read.clone(), frames.clone());
            export.connect_clicked(move |_| {
                let Some(win) = weak.upgrade() else { return };
                let mut settings = read().normalised();
                if let Err(e) = win.export_stem(1, &settings.template) {
                    win.show_toast(&tr_format!("The file name is not valid: {e}", e = e));
                    return;
                }
                let targets: Vec<u32> = if frames.selected() == 1 {
                    win.imp().roll.borrow().as_ref().map(|r| r.frames.iter().filter(|f| f.raw.is_some()).map(|f| f.index).collect()).unwrap_or_default()
                } else {
                    selection.clone()
                };
                if pair.is_active() {
                    dialog.close();
                    win.queue_dust_pairs(&targets, settings);
                    return;
                }
                settings.metadata = win.export_settings().metadata;
                let destination = if immich.is_active() {
                    let Some(dest) = win.immich_destination(settings.embed_metadata, replace.is_active()) else {
                        win.open_immich(dialog.upcast_ref(), Some(&configure));
                        return;
                    };
                    Some(dest)
                } else {
                    None
                };
                if let Some(roll) = win.imp().roll.borrow_mut().as_mut() {
                    roll.settings.export = settings;
                } else {
                    // No roll yet: the one made by the first scan starts from the preferences,
                    // so hold the choice there for this session (it is not saved to disk).
                    win.imp().prefs.borrow_mut().export = settings;
                }
                win.schedule_autosave();
                dialog.close();
                if targets.is_empty() {
                    win.show_toast(tr("Choose a scanned frame to export"));
                } else {
                    win.queue_destinations(&targets, destination, omit_location.is_active());
                }
            });
        }
        super::chrome::present_labelled(&dialog);
    }
}
