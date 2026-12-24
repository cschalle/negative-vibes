//! Roll defaults, selection overrides and reusable metadata presets.
use super::Window;
use crate::i18n::tr;
use adw::prelude::*;
use adw::subclass::prelude::ObjectSubclassIsExt;
use nv_export::metadata::{self, Metadata};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

fn entry(title: &str) -> adw::EntryRow {
    adw::EntryRow::builder().title(title).build()
}

#[derive(Clone)]
struct Form {
    creator: adw::EntryRow,
    title: adw::EntryRow,
    headline: adw::EntryRow,
    caption: adw::EntryRow,
    keywords: adw::EntryRow,
    copyright: adw::EntryRow,
    credit: adw::EntryRow,
    source: adw::EntryRow,
    instructions: adw::EntryRow,
    city: adw::EntryRow,
    province: adw::EntryRow,
    country: adw::EntryRow,
    place: adw::EntryRow,
    gps: adw::EntryRow,
    share: adw::SwitchRow,
    mixed_share: adw::ComboRow,
    replace_place: Rc<Cell<bool>>,
    date: adw::EntryRow,
    camera: adw::EntryRow,
    lens: adw::EntryRow,
    film: adw::EntryRow,
    scanner: adw::EntryRow,
}

impl Form {
    fn new() -> Self {
        Self {
            creator: entry(tr("Photographer")),
            title: entry(tr("Title")),
            headline: entry(tr("Headline")),
            caption: entry(tr("Description")),
            keywords: entry(tr("Keywords")),
            copyright: entry(tr("Copyright")),
            credit: entry(tr("Credit")),
            source: entry(tr("Source")),
            instructions: entry(tr("Special Instructions")),
            city: entry(tr("City")),
            province: entry(tr("State or Province")),
            country: entry(tr("Country")),
            place: entry(tr("Place or address")),
            gps: entry(tr("Latitude, longitude")),
            share: adw::SwitchRow::builder()
                .title(tr("Include location in exports"))
                .subtitle(tr("When off, place names and GPS stay in this roll and are not sent to Immich."))
                .build(),
            mixed_share: adw::ComboRow::builder()
                .title(tr("Location in exports"))
                .model(&gtk::StringList::new(&[tr("Keep each photo’s setting"), tr("Omit from all selected photos"), tr("Include in all selected photos")]))
                .build(),
            replace_place: Rc::new(Cell::new(false)),
            date: entry(tr("Date Taken")),
            camera: entry(tr("Camera")),
            lens: entry(tr("Lens")),
            film: entry(tr("Film")),
            scanner: entry(tr("Scanner name (automatic if empty)")),
        }
    }

    fn fill_place(&self, m: &Metadata) {
        self.place.set_text(&m.place);
        self.city.set_text(&m.city);
        self.province.set_text(&m.province);
        self.country.set_text(&m.country);
        self.gps.set_text(&m.gps);
        self.share.set_active(!m.private_location && has_location(m));
    }

    fn replace_place(&self, m: &Metadata) {
        self.fill_place(m);
        // Reusing an address does not grant permission to share it.
        self.share.set_active(false);
        self.mixed_share.set_selected(1);
        self.replace_place.set(true);
    }

    fn fill(&self, m: &Metadata) {
        self.creator.set_text(&m.creator);
        self.title.set_text(&m.title);
        self.headline.set_text(&m.headline);
        self.caption.set_text(&m.caption);
        self.keywords.set_text(&m.keywords.join(", "));
        self.copyright.set_text(&m.copyright);
        self.credit.set_text(&m.credit);
        self.source.set_text(&m.source);
        self.instructions.set_text(&m.instructions);
        self.fill_place(m);
        self.date.set_text(&m.date_taken);
        self.camera.set_text(&m.camera);
        self.lens.set_text(&m.lens);
        self.film.set_text(&m.film_stock);
        self.scanner.set_text(&m.scanner);
    }

    fn read(&self) -> Result<Metadata, &'static str> {
        let mut m = Metadata {
            creator: self.creator.text().into(),
            title: self.title.text().into(),
            headline: self.headline.text().into(),
            caption: self.caption.text().into(),
            keywords: Metadata::parse_keywords(&self.keywords.text()),
            copyright: self.copyright.text().into(),
            credit: self.credit.text().into(),
            source: self.source.text().into(),
            instructions: self.instructions.text().into(),
            city: self.city.text().into(),
            province: self.province.text().into(),
            country: self.country.text().into(),
            place: self.place.text().into(),
            gps: self.gps.text().into(),
            private_location: if self.mixed_share.get_visible() { self.mixed_share.selected() != 2 } else { !self.share.is_active() },
            date_taken: self.date.text().replace('/', "-"),
            camera: self.camera.text().into(),
            lens: self.lens.text().into(),
            film_stock: self.film.text().into(),
            scanner: self.scanner.text().into(),
        }
        .cleaned();
        if !metadata::valid_date(&m.date_taken) {
            return Err(tr("Check the date. Use a year, year and month, or a full date."));
        }
        if !m.gps.is_empty() {
            let Some([lat, lon]) = m.coordinates() else {
                return Err(tr("Check the coordinates. Latitude must be between −90 and 90, longitude between −180 and 180."));
            };
            // Store just the coordinates, never a pasted URL or its query.
            m.gps = format!("{lat}, {lon}");
        }
        Ok(m)
    }
}

fn has_location(m: &Metadata) -> bool {
    [&m.place, &m.city, &m.province, &m.country, &m.gps].iter().any(|s| !s.is_empty())
}

fn location_name(m: &Metadata) -> String {
    [&m.place, &m.city, &m.province, &m.country, &m.gps].into_iter().map(String::as_str).filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ")
}

impl Window {
    pub(super) fn open_metadata_dialog(&self) {
        self.metadata_for(self.upcast_ref(), false);
    }

    pub(super) fn metadata_for(&self, parent: &gtk::Window, use_selection: bool) {
        let selected = self.selected_indices();
        let count = selected.len();
        let Some(roll) = self.imp().roll.borrow().clone() else {
            self.show_toast(tr("Open or create a roll first."));
            return;
        };
        let base = roll.settings.export.metadata.clone();
        let mut common = None::<Metadata>;
        let mut mixed = false;
        let mut locations = std::collections::BTreeMap::new();
        if has_location(&base) {
            locations.insert(location_name(&base), base.clone());
        }
        for f in &roll.frames {
            let mut m = base.clone();
            f.metadata.apply_to(&mut m);
            if has_location(&m) {
                locations.insert(location_name(&m), m.clone());
            }
            if selected.contains(&f.index) {
                if let Some(c) = &mut common {
                    mixed |= c.private_location != m.private_location || location_name(c) != location_name(&m);
                    c.retain_common(&m);
                } else {
                    common = Some(m);
                }
            }
        }
        let mut choices = [base, common.unwrap_or_default()];
        // In a mixed selection the initial combo choice leaves every
        // sharing decision alone. Never infer consent from a blank field.
        if mixed {
            choices[1].private_location = true;
        }
        for m in &mut choices {
            if !has_location(m) {
                m.private_location = true;
            }
        }
        let scope = adw::ComboRow::builder()
            .title(tr("Apply to"))
            .model(&gtk::StringList::new(&[tr("Whole Roll"), &tr_format!("Selected frames ({count})", count = count)]))
            .sensitive(count > 0)
            .selected(u32::from(use_selection && count > 0))
            .build();
        let reset = adw::SwitchRow::builder().title(tr("Use roll defaults again")).subtitle(tr("Remove all individual metadata from the selection.")).build();
        let replace =
            adw::SwitchRow::builder().title(tr("Also update individual values")).subtitle(tr("Replace photo-specific values only for the fields you change here.")).build();
        let target = adw::PreferencesGroup::builder().description(tr("Only changed fields are applied. Mixed values are shown as empty.")).build();
        target.add(&scope);
        target.add(&reset);
        target.add(&replace);

        let form = Form::new();
        let picture = adw::PreferencesGroup::builder()
            .title(tr("Picture"))
            .description(tr("Dates may be partial, for example 1987, 1987-06 or 1987-06-15. Separate keywords with commas."))
            .build();
        for row in [&form.title, &form.caption, &form.date, &form.keywords, &form.creator] {
            picture.add(row);
        }
        let place = adw::PreferencesGroup::builder().title(tr("Location")).description(tr("Paste map coordinates such as 41.98, 2.82 or enter a place name.")).build();
        if !locations.is_empty() {
            let names: Vec<_> = std::iter::once(tr("Custom")).chain(locations.keys().map(String::as_str)).collect();
            let known = adw::ComboRow::builder().title(tr("Places in this roll")).model(&gtk::StringList::new(&names)).build();
            let form = form.clone();
            known.connect_selected_notify(move |row| {
                if let Some(i) = (row.selected() as usize).checked_sub(1)
                    && let Some(m) = locations.values().nth(i)
                {
                    form.replace_place(m);
                    row.set_selected(0);
                }
            });
            place.add(&known);
        }
        for row in [&form.place, &form.city, &form.province, &form.country, &form.gps] {
            place.add(row);
            let decision = form.mixed_share.downgrade();
            row.connect_changed(move |_| {
                if let Some(decision) = decision.upgrade()
                    && decision.get_visible()
                    && decision.selected() == 0
                {
                    decision.set_selected(1);
                }
            });
        }
        place.add(&form.share);
        place.add(&form.mixed_share);
        let clear = adw::ActionRow::builder().title(tr("Clear location")).activatable(true).build();
        clear.add_suffix(&gtk::Image::from_icon_name("edit-clear-symbolic"));
        let fields = form.clone();
        clear.connect_activated(move |_| fields.replace_place(&Metadata::default()));
        place.add(&clear);
        let scanner = self
            .selected()
            .and_then(|i| roll.frame(i)?.raw.as_ref().map(|r| r.scan.scanner.clone()))
            .filter(|s| !s.is_empty())
            .or_else(|| roll.device_id.clone())
            .unwrap_or_else(|| self.imp().scanner_name.borrow().clone());
        let gear = adw::PreferencesGroup::builder()
            .title(tr("Original Photograph"))
            .description(if scanner.is_empty() {
                tr("The scanner is recorded automatically when scanning.").to_owned()
            } else {
                tr_format!("Scanner detected: {scanner}", scanner = scanner)
            })
            .build();
        for row in [&form.camera, &form.lens, &form.film, &form.scanner] {
            gear.add(row);
        }
        let rights = adw::PreferencesGroup::builder().title(tr("Credits and rights")).build();
        for row in [&form.headline, &form.copyright, &form.credit, &form.source, &form.instructions] {
            rights.add(row);
        }

        let status = gtk::Label::builder().wrap(true).xalign(0.0).margin_start(16).margin_end(16).css_classes(["caption"]).build();
        let presets = presets_group(&form, &status);
        let page = adw::PreferencesPage::new();
        let groups = [picture, place, gear, rights, presets];
        page.add(&target);
        for group in &groups {
            page.add(group);
        }
        reset.connect_active_notify(move |row| {
            for group in &groups {
                group.set_sensitive(!row.is_active());
            }
        });
        let initial = Rc::new(choices);
        let change = {
            let (initial, form, reset, replace) = (initial.clone(), form.clone(), reset.clone(), replace.clone());
            move |scope: &adw::ComboRow| {
                let single = scope.selected() == 1;
                form.fill(&initial[scope.selected() as usize]);
                form.share.set_visible(!(single && mixed));
                form.mixed_share.set_visible(single && mixed);
                form.mixed_share.set_selected(0);
                form.replace_place.set(false);
                reset.set_active(false);
                reset.set_visible(single);
                replace.set_visible(!single);
            }
        };
        change(&scope);
        scope.connect_selected_notify(change);

        let dialog = adw::Window::builder().transient_for(parent).modal(true).title(tr("Metadata")).default_width(550).default_height(740).build();
        let cancel = gtk::Button::builder().label(tr("Cancel")).build();
        let apply = gtk::Button::builder().label(tr("Apply")).css_classes(["suggested-action"]).build();
        let header = adw::HeaderBar::builder().show_end_title_buttons(false).show_start_title_buttons(false).build();
        header.pack_start(&cancel);
        header.pack_end(&apply);
        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.append(&header);
        content.append(&status);
        content.append(&page);
        dialog.set_content(Some(&content));
        let d = dialog.downgrade();
        cancel.connect_clicked(move |_| {
            if let Some(d) = d.upgrade() {
                d.close();
            }
        });
        let (weak, d) = (self.downgrade(), dialog.downgrade());
        let roll_id = roll.id;
        apply.connect_clicked(move |_| {
            let Some(win) = weak.upgrade() else { return };
            let which = scope.selected() as usize;
            let before = &initial[which];
            let after = match form.read() {
                Ok(m) => m,
                Err(message) if !reset.is_active() => {
                    status.set_label(message);
                    return;
                }
                Err(_) => Metadata::default(),
            };
            {
                let mut document = win.imp().roll.borrow_mut();
                let Some(roll) = document.as_mut().filter(|r| r.id == roll_id) else { return };
                let base = &mut roll.settings.export.metadata;
                if which == 0 {
                    if replace.is_active() {
                        for f in &mut roll.frames {
                            f.metadata.clear_changes(before, &after);
                            if form.replace_place.get() {
                                f.metadata.replace_location(None);
                            }
                        }
                    }
                    *base = after;
                } else {
                    let replace_place = form.replace_place.get();
                    let location_changed = replace_place || location_name(before) != location_name(&after);
                    let preserve_sharing = mixed && form.mixed_share.selected() == 0;
                    for idx in &selected {
                        if let Some(f) = roll.frames.iter_mut().find(|f| f.index == *idx) {
                            if reset.is_active() {
                                f.metadata = Default::default();
                            } else {
                                let previous = (preserve_sharing && location_changed).then(|| {
                                    let mut m = base.clone();
                                    f.metadata.apply_to(&mut m);
                                    m.private_location || !has_location(&m)
                                });
                                f.metadata.edit(before, &after, base);
                                if replace_place {
                                    f.metadata.replace_location(Some(&after));
                                }
                                if location_changed || (mixed && !preserve_sharing) {
                                    f.metadata.private_location = Some(previous.unwrap_or(after.private_location));
                                }
                            }
                        }
                    }
                }
            }
            if win.save_roll().is_some() {
                win.show_toast(if which == 0 { tr("Metadata saved for this roll") } else { tr("Metadata saved for the selection") });
                if let Some(d) = d.upgrade() {
                    d.close();
                }
            }
        });
        super::chrome::present_labelled(&dialog);
    }
}

fn presets_group(form: &Form, status: &gtk::Label) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder().title(tr("Metadata presets")).build();
    let presets = Rc::new(RefCell::new(metadata::list_presets()));
    let row = adw::ComboRow::builder().title(tr("Preset")).build();
    let refill = {
        let (presets, row) = (presets.clone(), row.downgrade());
        Rc::new(move || {
            let Some(row) = row.upgrade() else { return };
            *presets.borrow_mut() = metadata::list_presets();
            let items = presets.borrow();
            let names: Vec<_> = std::iter::once(tr("Custom")).chain(items.iter().map(|p| p.0.as_str())).collect();
            row.set_model(Some(&gtk::StringList::new(&names)));
            row.set_selected(0);
        })
    };
    refill();
    let (items, fields) = (presets.clone(), form.clone());
    row.connect_selected_notify(move |r| {
        if let Some(i) = (r.selected() as usize).checked_sub(1)
            && let Some((_, m)) = items.borrow().get(i)
        {
            fields.fill(m);
        }
    });
    let name = entry(tr("Save These Fields as Preset"));
    let save = gtk::Button::builder().label(tr("Save")).valign(gtk::Align::Center).build();
    let delete = gtk::Button::builder().label(tr("Delete Selected")).valign(gtk::Align::Center).css_classes(["destructive-action"]).build();
    name.add_suffix(&save);
    group.add(&row);
    group.add(&name);
    group.add(&delete);
    let status = status.clone();
    {
        let (form, name, status, refill) = (form.clone(), name.downgrade(), status.clone(), refill.clone());
        save.connect_clicked(move |_| {
            let Some(name) = name.upgrade() else { return };
            let m = match form.read() {
                Ok(m) => m,
                Err(e) => {
                    status.set_label(e);
                    return;
                }
            };
            match metadata::save_preset(&name.text(), &m) {
                Ok(_) => {
                    status.set_label(tr("Preset saved."));
                    refill();
                }
                Err(e) => status.set_label(&tr_format!("Not saved: {e}", e = e)),
            }
        });
    }
    delete.connect_clicked(move |_| {
        let Some(i) = (row.selected() as usize).checked_sub(1) else {
            status.set_label(tr("Choose a preset to delete."));
            return;
        };
        let Some(name) = presets.borrow().get(i).map(|p| p.0.clone()) else { return };
        match metadata::delete_preset(&name) {
            Ok(()) => {
                status.set_label(&tr_format!("Deleted “{name}”.", name = name));
                refill();
            }
            Err(e) => status.set_label(&tr_format!("Not deleted: {e}", e = e)),
        }
    });
    group
}
