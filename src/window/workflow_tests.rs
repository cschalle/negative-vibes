//! GTK integration test. The app here has no worker; synthetic SANE events
//! exercise the real UI, TIFF writers and asynchronous frame loader.
use super::*;
use std::time::{Duration, Instant};

#[track_caller]
pub(super) fn wait_for(ready: impl Fn() -> bool) {
    let start = Instant::now();
    while !ready() {
        assert!(start.elapsed() < Duration::from_secs(45), "UI did not settle");
        glib::MainContext::default().iteration(false);
        std::thread::sleep(Duration::from_millis(2));
    }
}

pub(super) fn snapshot(widget: &impl IsA<gtk::Window>, name: &str) {
    let Some(dir) = std::env::var_os("NV_UI_SNAPSHOTS") else { return };
    let widget = widget.upcast_ref::<gtk::Window>();
    let start = Instant::now();
    wait_for(|| start.elapsed() > Duration::from_millis(220));
    let image = gtk::WidgetPaintable::new(Some(widget));
    let shot = gtk::Snapshot::new();
    image.snapshot(&shot, f64::from(widget.width()), f64::from(widget.height()));
    if let Some(node) = shot.to_node() {
        let texture = widget.renderer().unwrap().render_texture(&node, None);
        texture.save_to_png(std::path::Path::new(&dir).join(format!("{name}.png"))).unwrap();
    }
}

pub(super) fn feed_image(win: &Window, value: u8) {
    win.handle_scan_event(ScanEvent::ScanStarted { width_px: 96, height_px: Some(64), bytes_per_line: 96 * 3, depth: 8, channels: 3 });
    win.handle_scan_event(ScanEvent::DataChunk { offset: 0, data: vec![value; 96 * 64 * 3] });
}

#[test]
#[ignore = "Needs a GTK display: run with xvfb-run and dbus-run-session"]
fn edit_selection_during_scan_and_switch_rolls() {
    adw::init().unwrap();
    let app = gtk::Application::builder().application_id("io.github.cschalle.NegativeVibes.UITest").flags(gio::ApplicationFlags::NON_UNIQUE).build();
    app.register(None::<&gio::Cancellable>).unwrap();
    for name in ["preview", "scan", "cancel-scan"] {
        app.add_action(&gio::SimpleAction::new(name, None));
    }
    let win = Window::new(&app);
    let imp = win.imp();
    imp.scan_state.replace(imp::ScanUiState::Ready { device_name: "test:0".into() });
    imp.prefs.borrow_mut().completion_sound = false;
    imp.google_token_checked.set(true);
    let dir = std::env::temp_dir().join(format!("nv-window-{}", glib::uuid_string_random()));
    assert!(win.create_named_roll(&dir, "Estiu", false));
    let old = imp.roll_root.borrow().clone().unwrap();
    imp.roll.borrow_mut().as_mut().unwrap().settings.export.after_scan = false;
    win.present();
    // Let libadwaita apply its responsive breakpoints before the test
    // starts toggling sidebars or feeding synthetic acquisition events.
    let ticks = std::rc::Rc::new(std::cell::Cell::new(0));
    let count = ticks.clone();
    win.add_tick_callback(move |_, _| {
        count.set(count.get() + 1);
        if count.get() >= 2 { glib::ControlFlow::Break } else { glib::ControlFlow::Continue }
    });
    wait_for(|| ticks.get() >= 2);
    imp.scanner_name.replace("Plustek OpticFilm 8200i".into());
    snapshot(&win, "start");
    imp.image_type_row.borrow().as_ref().unwrap().set_selected(1);
    assert_eq!(win.effective_params(1).image_type, nv_process::params::ImageType::BwNegative);
    for idx in 1..=3 {
        win.start_preview();
        assert_eq!(imp.scan_target.get(), Some(idx));
        feed_image(&win, 20 * idx as u8);
        if idx == 3 {
            win.select_frame(1);
            wait_for(|| win.has_image());
        }
        win.handle_scan_event(ScanEvent::ScanDone);
        wait_for(|| !imp.busy.get());
        if idx == 3 {
            assert_eq!(win.selected(), Some(1));
            win.select_frame(3);
            wait_for(|| win.has_image());
        }
        assert!(imp.preview_ready.get());
        win.start_final_scan();
        assert_eq!(imp.scan_target.get(), Some(idx));
        feed_image(&win, 30 * idx as u8);
        if idx == 3 {
            let list = imp.frame_list.borrow().clone().unwrap();
            assert!(list.is_sensitive());
            assert!(!list.activates_on_single_click());
            win.select_frame(1);
            wait_for(|| win.has_image());
            assert_eq!(win.selected_indices(), [1]);
            let mut first = imp.proc_params.borrow().clone().unwrap();
            first.conversion.exposure = 0.5;
            win.commit_params(first);
            win.handle_scan_event(ScanEvent::Progress(0.75));
            assert_eq!(win.effective_params(1).conversion.exposure, 0.5);
            assert_ne!(win.effective_params(3).conversion.exposure, 0.5);
            assert_eq!(imp.scan_target.get(), Some(3));
            list.select_row(Some(&list.row_at_index(1).unwrap()));
            assert_eq!(win.selected_indices(), [1, 2]);
            wait_for(|| win.has_image());
            assert!(!win.create_named_roll(&dir, "Busy", false));
            rotate_from_context_menu(&win);
            assert_eq!([win.orientation_of(1).rotation, win.orientation_of(2).rotation, win.orientation_of(3).rotation], [1, 1, 0]);
            let mut params = imp.proc_params.borrow().clone().unwrap();
            params.conversion.exposure = 1.25;
            win.commit_params(params);
            for i in [1, 2] {
                assert_eq!(win.effective_params(i).conversion.exposure, 1.25);
            }
            assert_ne!(win.effective_params(3).conversion.exposure, 1.25);
            win.do_undo();
            assert_eq!(win.effective_params(1).conversion.exposure, 0.5);
            assert_ne!(win.effective_params(2).conversion.exposure, 1.25);
            win.do_undo();
            assert_eq!(win.orientation_of(1).rotation, 0);
            win.do_redo();
            win.do_redo();
            assert_eq!(win.orientation_of(2).rotation, 1);
            assert_eq!(win.effective_params(1).conversion.exposure, 1.25);
            snapshot(&win, "scanning");
        }
        let first = imp.thumb_widgets.borrow()[&1].0.clone();
        win.handle_scan_event(ScanEvent::ScanDone);
        wait_for(|| !imp.busy.get());
        if idx == 3 {
            assert_eq!(imp.thumb_widgets.borrow()[&1].0, first);
            assert_eq!(imp.scan_target.get(), None);
        }
    }
    assert_eq!(win.selected_indices(), [1, 2]);
    assert_eq!(imp.frame_list.borrow().as_ref().unwrap().selected_rows().len(), 2);
    assert!(!imp.preview_ready.get());
    check_metadata(&win);
    check_mixed_locations(&win);
    imp.roll.borrow_mut().as_mut().unwrap().settings.export.folder = Some(dir.join("exports"));
    imp.prefs.borrow_mut().open_after_export = false;
    win.queue_export(&[1, 2]);
    assert!(win.create_named_roll(&dir, "Estiu", false));
    wait_for(|| imp.export_jobs.borrow().iter().all(|job| matches!(job.state, super::export::JobState::Done(_))));
    assert_eq!(RollStore::open(&old).unwrap().exports().len(), 2);
    assert!(RollStore::open(imp.roll_root.borrow().as_ref().unwrap()).unwrap().exports().is_empty());
    assert_ne!(imp.roll_root.borrow().as_ref(), Some(&old));
    assert!(!win.has_image());
    assert!(win.selected_indices().is_empty());
    assert!(imp.roll.borrow().as_ref().unwrap().frames.is_empty());
    let saved = RollStore::open(&old).unwrap();
    for f in &saved.roll.frames {
        let buf = nv_store::RawReader::read(&saved.raw_path(&f.raw.as_ref().unwrap().filename)).unwrap();
        assert_eq!(buf.as_bytes()[0], f.index as u8 * 30);
    }
    win.open_roll_at(&old);
    wait_for(|| win.has_image());
    assert_eq!(win.orientation_of(1).rotation, 1);
    assert_eq!(win.effective_params(2).conversion.exposure, 1.25);
    assert_eq!(win.orientation_of(3).rotation, 0);
    assert_eq!(win.frame_metadata(1, &win.export_settings()).1.scanner, "Plustek OpticFilm 8200i");
    gio::prelude::ActionGroupExt::activate_action(&win, "copy-look", None);
    win.select_frame(3);
    wait_for(|| win.has_image());
    gio::prelude::ActionGroupExt::activate_action(&win, "paste-look", None);
    assert_eq!(win.effective_params(3).conversion.exposure, 1.25);
    assert_eq!(win.orientation_of(3).rotation, 0);
    gio::prelude::ActionGroupExt::activate_action(&win, "lock-film-base", None);
    assert!(win.effective_params(2).conversion.film_base.is_some());
    check_immich_queue(&win);
    if let Some(split) = imp.inner_split.borrow().as_ref() {
        split.set_show_sidebar(true);
    }
    snapshot(&win, "editing");
    for name in ["immich", "new-roll", "rename-roll", "rename-frame", "selection-metadata", "metadata", "export", "preferences"] {
        gio::prelude::ActionGroupExt::activate_action(&win, name, None);
        let dialogs = gtk::Window::list_toplevels();
        for dialog in dialogs.iter().filter_map(|w| w.downcast_ref::<gtk::Window>()) {
            if dialog.transient_for().is_some() && dialog.is_visible() {
                snapshot(dialog, name);
                dialog.close();
            }
        }
    }
    check_shared_raw(&win);
    check_scanner_picker(&win);
    // Two actual Plustek negatives supplied with the project, in a fresh
    // named roll. This also covers importing into a just-created directory.
    assert!(win.create_named_roll(&dir, "Tulipes", false));
    let samples = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/fixtures/plustek8200i");
    win.import_raw_files(vec![samples.join("tulip-600.pnm"), samples.join("tulip-600-repeat.pnm")]);
    wait_for(|| !imp.busy.get() && win.has_image() && imp.thumbs.borrow().len() == 2);
    assert_eq!(win.roll_name(), "Tulipes");
    gio::prelude::ActionGroupExt::activate_action(&win, "select-all-frames", None);
    assert_eq!(win.selected_indices(), [1, 2]);
    assert!(win.frame_metadata(2, &win.export_settings()).0.scanner.is_empty());
    assert_eq!(win.effective_params(1).image_type, nv_process::params::ImageType::ColourNegative);
    wait_for(|| imp.histogram.borrow().is_some() && !imp.render_busy.get());
    assert!(imp.canvas_picture.borrow().as_ref().unwrap().paintable().is_some());
    assert!(imp.last_rgb.borrow().2.len() > 300_000);
    snapshot(&win, "tulipes");
    check_dust_pair_export(&win);
    super::batch::check_advance_buttons(&win);
    check_infrared_guard(&win);
    win.close();
    std::fs::remove_dir_all(dir).unwrap();
}

fn check_dust_pair_export(win: &Window) {
    let imp = win.imp();
    let dir = imp.roll_root.borrow().clone().unwrap().join("retouch");
    imp.roll.borrow_mut().as_mut().unwrap().settings.export.folder = Some(dir.clone());
    let settings = win.export_settings();
    let switch = |dialog: &gtk::Window, name: &str| find(dialog, &|r: &adw::SwitchRow| r.title() == tr(name)).unwrap();
    let button = |dialog: &gtk::Window| find(dialog, &|b: &gtk::Button| b.label().as_deref() == Some(tr("Export"))).unwrap();
    // Only the first input has a matching infrared file. Never substitute
    // software silently for the second member of a mixed selection.
    let dialog = show_dialog(win, "export");
    switch(&dialog, "Photo and dust mask").set_active(true);
    assert!(!button(&dialog).is_sensitive());
    dialog.close();

    imp.roll.borrow_mut().as_mut().unwrap().frame_mut(2).unwrap().overrides.dust_method = Some(nv_process::DustMethod::Software);
    let dialog = show_dialog(win, "export");
    switch(&dialog, "Send to Google Photos").set_active(true);
    switch(&dialog, "Send this export to Immich").set_active(true);
    set_field(&dialog, "File Name", "photo-{frame}");
    switch(&dialog, "Photo and dust mask").set_active(true);
    assert!(button(&dialog).is_sensitive());
    snapshot(&dialog, "dust-pair");
    let first = imp.export_jobs.borrow().len();
    button(&dialog).emit_clicked();
    assert_eq!(win.export_settings(), settings);
    assert_eq!(imp.export_jobs.borrow().len(), first + 2);
    wait_for(|| !win.exports_active());
    for job in &imp.export_jobs.borrow()[first..] {
        assert!(job.spec.is_none() && job.immich.is_none() && !job.settings.google_photos);
        let super::export::JobState::Done(photo) = &job.state else { panic!("{:?}", job.state) };
        assert!(photo.starts_with(&dir) && photo.is_file());
        assert!(photo.with_file_name(format!("photo-{}-dust-mask.png", job.frame)).is_file());
    }
    imp.roll.borrow_mut().as_mut().unwrap().frame_mut(2).unwrap().overrides.dust_method = None;
}

/// A scanner and an imported four-channel file both offer IR. Film type
/// must still gate acquisition and detection independently of the editor.
fn check_infrared_guard(win: &Window) {
    use nv_process::{DustMethod, params::ImageType};
    let imp = win.imp();
    assert_eq!(win.ensure_roll_and_frame(false), Some(1));
    win.set_scope(history::Scope::Frame);
    let mut buf = nv_image::FrameBuf::new(96, Some(64), 8, 4);
    buf.append(&[150; 96 * 64 * 4]);
    win.load_frame_buf_for_test(buf);
    let film = imp.image_type_row.borrow().clone().unwrap();
    let ir = imp.ir_row.borrow().clone().unwrap();
    let method = imp.dust_method_row.borrow().clone().unwrap();
    let mode = imp.dust_mode_row.borrow().clone().unwrap();
    let note = imp.dust_note_row.borrow().clone().unwrap();
    let toast = || imp.notification.borrow().as_ref().unwrap().title().unwrap();
    ir.set_active(true);
    assert!(win.scan_with_ir() && ir.is_sensitive() && mode.is_sensitive());
    for (index, kind) in [(1, ImageType::BwNegative), (2, ImageType::Positive), (3, ImageType::Kodachrome)] {
        film.set_selected(index);
        assert_eq!(win.effective_params(1).image_type, kind);
        assert_eq!(toast(), scan_settings::infrared_warning());
        assert!(!win.scan_with_ir() && !ir.is_active() && !ir.is_sensitive());
        assert!(!method.is_sensitive() && !mode.is_sensitive());
        assert!(note.property::<bool>("visible"));
        assert_eq!(note.subtitle().as_deref(), Some(scan_settings::infrared_warning()));
        ir.set_active(true);
        assert!(!ir.is_active() && !win.scan_with_ir());
        win.start_final_scan_of(1, None);
        assert!(!win.scan_with_ir());
        assert_eq!(toast(), tr("Scanning without infrared. Only colour negatives support infrared."));
        win.handle_scan_event(ScanEvent::Cancelled);
    }
    // Blocking IR does not edit the preference or silently run another filter.
    assert_eq!(win.effective_params(1).dust.method, DustMethod::Infrared);
    film.set_selected(0);
    assert!(ir.is_active() && win.scan_with_ir() && mode.is_sensitive());
    win.do_undo();
    assert!(!ir.is_active() && !mode.is_sensitive());
    note.activatable_widget().and_downcast::<gtk::Button>().unwrap().emit_clicked();
    assert_eq!(win.effective_params(1).dust.method, DustMethod::Software);
    assert!(mode.is_sensitive() && !method.is_sensitive());
    method.set_selected(0);
    assert_eq!(method.selected(), 1);
    assert_eq!(win.effective_params(1).dust.method, DustMethod::Software);

    // The preview being scanned may belong to a different film type.
    imp.roll.borrow_mut().as_mut().unwrap().add_frame();
    win.start_final_scan_of(2, None);
    assert!(win.scan_with_ir() && !ir.is_active());
    win.handle_scan_event(ScanEvent::Cancelled);
    film.set_selected(0);
    imp.roll.borrow_mut().as_mut().unwrap().frame_mut(2).unwrap().overrides.image_type = Some(ImageType::Positive);
    win.set_selection(vec![1, 2], Some(1));
    assert!(!ir.is_sensitive() && !method.is_sensitive());
    win.select_only(Some(1));
    assert!(ir.is_active() && method.is_sensitive());
    win.start_final_scan_of(2, None);
    assert!(!win.scan_with_ir() && ir.is_active());
    win.handle_scan_event(ScanEvent::Cancelled);

    // Choosing B&W before the next preview must apply to the empty frame,
    // even on a roll which already contains colour images.
    win.start_preview();
    feed_image(win, 120);
    win.handle_scan_event(ScanEvent::ScanDone);
    wait_for(|| !imp.busy.get());
    win.add_frame();
    let blank = win.selected().unwrap();
    film.set_selected(1);
    assert_eq!(win.effective_params(blank).image_type, ImageType::BwNegative);
    assert_eq!(win.effective_params(1).image_type, ImageType::ColourNegative);
    win.start_preview();
    assert_eq!(imp.scan_target.get(), Some(blank));
    assert!(!win.scan_with_ir() && !ir.is_sensitive());
    win.handle_scan_event(ScanEvent::Cancelled);
}

#[path = "../../tests/support/immich.rs"]
mod mock_immich;

fn find<T: IsA<gtk::Widget>>(root: &impl IsA<gtk::Widget>, predicate: &impl Fn(&T) -> bool) -> Option<T> {
    let widget = root.upcast_ref::<gtk::Widget>();
    if let Some(result) = widget.clone().downcast::<T>().ok().filter(predicate) {
        return Some(result);
    }
    let mut child = widget.first_child();
    while let Some(w) = child {
        if let Some(result) = find(&w, predicate) {
            return Some(result);
        }
        child = w.next_sibling();
    }
    None
}

fn show_dialog(win: &Window, action: &str) -> gtk::Window {
    gio::prelude::ActionGroupExt::activate_action(win, action, None);
    gtk::Window::list_toplevels()
        .into_iter()
        .filter_map(|w| w.downcast::<gtk::Window>().ok())
        .find(|w| w.transient_for().as_ref() == Some(win.upcast_ref()) && w.is_visible())
        .unwrap()
}

fn set_field(dialog: &gtk::Window, name: &str, text: &str) {
    find(dialog, &|r: &adw::EntryRow| r.title() == tr(name)).unwrap_or_else(|| panic!("missing field {name}")).set_text(text);
}

fn apply(dialog: &gtk::Window) {
    find(dialog, &|b: &gtk::Button| b.label().as_deref() == Some(tr("Apply"))).unwrap().emit_clicked();
}

fn check_metadata(win: &Window) {
    let dialog = show_dialog(win, "metadata");
    set_field(&dialog, "Description", "El primer carrete");
    set_field(&dialog, "Date Taken", "1987/02/29");
    apply(&dialog);
    assert!(dialog.is_visible());
    set_field(&dialog, "Date Taken", "1987/06");
    set_field(&dialog, "Place or address", "Pont de Pedra");
    set_field(&dialog, "Latitude, longitude", "https://www.openstreetmap.org/?mlat=41.98&mlon=2.82#map=12/41.9/2.5");
    let share = find(&dialog, &|r: &adw::SwitchRow| r.title() == tr("Include location in exports")).unwrap();
    assert!(!share.is_active());
    share.set_active(true);
    apply(&dialog);
    assert!(!dialog.is_visible());
    let dialog = show_dialog(win, "selection-metadata");
    assert_eq!(find(&dialog, &|r: &adw::ComboRow| r.title() == tr("Apply to")).unwrap().selected(), 1);
    set_field(&dialog, "Date Taken", "1990");
    set_field(&dialog, "Description", "La selecció");
    set_field(&dialog, "Latitude, longitude", "40,5; -2,25");
    set_field(&dialog, "Place or address", "Local");
    find(&dialog, &|r: &adw::SwitchRow| r.title() == tr("Include location in exports")).unwrap().set_active(false);
    apply(&dialog);
    assert!(!dialog.is_visible());
    let settings = win.export_settings();
    for i in [1, 2] {
        let (m, info) = win.frame_metadata(i, &settings);
        assert!(m.gps.is_empty() && m.place.is_empty());
        assert_eq!(m.caption, "La selecció");
        assert_eq!(m.date_taken, "1990");
        assert_eq!(info.scanner, "Plustek OpticFilm 8200i");
    }
    assert!(win.upload_description(1, &settings).contains("La selecció"));
    let disabled = nv_export::ExportSettings { embed_metadata: false, ..settings.clone() };
    assert!(win.upload_description(1, &disabled).is_empty());
    let general = win.frame_metadata(3, &settings).0;
    assert_eq!(general.place, "Pont de Pedra");
    assert_eq!(general.coordinates(), Some([41.98, 2.82]));
    assert_eq!(general.date_taken, "1987-06");
    assert_eq!(general.caption, "El primer carrete");
    let roll = win.imp().roll_root.borrow().clone().unwrap();
    let saved = RollStore::open(&roll).unwrap();
    assert_eq!(saved.roll.frame(2).unwrap().metadata.gps.as_deref(), Some("40.5, -2.25"));
}

fn check_mixed_locations(win: &Window) {
    // The first location is private. The third follows a public roll default.
    let saved = win.imp().roll.borrow().as_ref().unwrap().frames.clone();
    let focus = win.selected();
    win.set_selection(vec![1, 3], Some(1));
    win.sync_list_selection();
    let change = |mode: u32| {
        let d = show_dialog(win, "selection-metadata");
        let choices = find(&d, &|r: &adw::ComboRow| r.title() == tr("Location in exports")).unwrap();
        assert!(choices.is_visible());
        assert_eq!(choices.selected(), 0);
        choices.set_selected(mode);
        set_field(&d, "Photographer", "Test");
        apply(&d);
    };
    let exported = |i| win.frame_metadata(i, &win.export_settings()).0;
    change(0);
    assert!(exported(1).gps.is_empty());
    assert_eq!(exported(3).coordinates(), Some([41.98, 2.82]));
    change(1);
    assert!(exported(1).gps.is_empty() && exported(3).gps.is_empty());
    change(2);
    assert_eq!(exported(1).coordinates(), Some([40.5, -2.25]));
    assert_eq!(exported(3).coordinates(), Some([41.98, 2.82]));
    let d = show_dialog(win, "selection-metadata");
    find(&d, &|r: &adw::ActionRow| r.title() == tr("Clear location")).unwrap().emit_by_name::<()>("activated", &[]);
    apply(&d);
    for idx in [1, 3] {
        assert!(exported(idx).gps.is_empty());
        assert_eq!(exported(idx).creator, "Test");
        assert_eq!(win.imp().roll.borrow().as_ref().unwrap().frame(idx).unwrap().metadata.gps.as_deref(), Some(""));
    }
    assert_eq!(exported(1).date_taken, "1990");
    assert_eq!(exported(3).date_taken, "1987-06");
    win.imp().roll.borrow_mut().as_mut().unwrap().frames = saved;
    win.set_selection(vec![1, 2], focus);
    win.sync_list_selection();
    win.save_roll().unwrap();
}

fn check_immich_queue(win: &Window) {
    use crate::immich::State;
    use mock_immich::{ALBUM, ASSET, ME, server};
    let (url, requests) = server(vec![(200, r#"{"major":3}"#), (200, ME), (201, ASSET), (200, r#"[{"success":true,"id":"photo-1"}]"#), (503, "{}"), (200, "{}")]);
    let client = nv_immich::Client::connect(&url, nv_immich::SignIn::ApiKey("only-a-test-key".into())).unwrap();
    let imp = win.imp();
    imp.immich_client.replace(Some(client));
    imp.immich_album.replace(Some(serde_json::from_str(ALBUM).unwrap()));
    let destination = win.immich_destination(true, false).unwrap();
    win.queue_destinations(&[3], Some(destination), true);
    assert!(win.exports_active());
    let state = || imp.export_jobs.borrow().last().unwrap().immich.as_ref().unwrap().state.clone();
    wait_for(|| matches!(state(), State::Failed(_)));
    assert!(matches!(state(), State::Failed(nv_immich::Error::Http(503))));
    let list = imp.queue_list.borrow().clone().unwrap();
    find(&list, &|b: &gtk::Button| b.tooltip_text().as_deref() == Some(tr("Retry Immich upload"))).unwrap().emit_clicked();
    wait_for(|| !win.exports_active());
    assert!(matches!(state(), State::Done { duplicate: false }));
    let requests = requests.join().unwrap();
    assert!(requests[2].contains("El primer carrete") && requests[2].contains("1987-06"));
    assert!(requests[2].contains("Plustek OpticFilm 8200i"));
    assert!(!requests[2].contains("Pont de Pedra") && !requests[2].contains("GPSLatitude"));
    assert!(requests[3].starts_with("PUT /photos/api/albums/album-1/assets "));
    for request in &requests[4..] {
        assert!(request.starts_with("PUT /photos/api/assets/photo-1 "));
        assert!(!request.contains("latitude") && !request.contains("dateTimeOriginal"));
    }
    assert_eq!(win.frame_metadata(3, &win.export_settings()).0.coordinates(), Some([41.98, 2.82]));
    imp.immich_client.take();
    imp.immich_album.take();
}

fn rotate_from_context_menu(win: &Window) {
    let imp = win.imp();
    let split = imp.outer_split.borrow().clone().unwrap();
    let was_visible = split.shows_sidebar();
    split.set_show_sidebar(true);
    let list = imp.frame_list.borrow().clone().unwrap();
    let row = list.row_at_index(0).unwrap();
    // A mapped row can still have a stale allocation after the sidebar opens.
    // Wait until GTK hit-tests the actual point used by the secondary click.
    let center = || row.allocation().y() + row.height() / 2;
    wait_for(|| row.is_mapped() && row.height() > 0 && list.row_at_y(center()).as_ref() == Some(&row));
    let click = list
        .observe_controllers()
        .iter::<glib::Object>()
        .filter_map(Result::ok)
        .filter_map(|obj| obj.downcast::<gtk::GestureClick>().ok())
        .find(|c| c.button() == gtk::gdk::BUTTON_SECONDARY)
        .unwrap();
    let y = f64::from(center());
    click.emit_by_name::<()>("pressed", &[&1i32, &12.0f64, &y]);
    let popup = find(&split.sidebar().unwrap(), &|w: &gtk::PopoverMenu| w.is_visible()).unwrap();
    assert_eq!(win.selected_indices(), [1, 2]);
    assert!(popup.menu_model().is_some_and(|m| m.n_items() >= 3));
    // GTK closes the popover before asking its ancestor for the action.
    popup.popdown();
    popup.activate_action("win.rotate-right", None).unwrap();
    wait_for(|| popup.parent().is_none());
    split.set_show_sidebar(was_visible);
}

fn check_shared_raw(win: &Window) {
    win.select_frame(1);
    wait_for(|| win.has_image());
    let original = win.frame_source(1).unwrap().path;
    gio::prelude::ActionGroupExt::activate_action(win, "duplicate-frame", None);
    let copy = win.selected().unwrap();
    assert_ne!(copy, 1);
    assert_eq!(win.frame_source(copy).unwrap().path, original);
    let dialog = show_dialog(win, "delete-frame").downcast::<adw::MessageDialog>().unwrap();
    dialog.response("delete");
    assert!(win.frame_source(copy).is_none());
    assert!(original.is_file());
    assert_eq!(win.frame_source(1).unwrap().path, original);
}

fn check_scanner_picker(win: &Window) {
    use nv_device::{DeviceCapabilities, HolderKind, IrStyle};
    let plustek = DeviceCapabilities {
        device_name: "genesys:libusb:001:002".into(),
        vendor: "Plustek".into(),
        model: "OpticFilm 8200i".into(),
        has_film_source: true,
        film_source_value: Some("Transparency Adapter".into()),
        ir_source_value: Some("Transparency Adapter Infrared".into()),
        ir: IrStyle::SeparateScan,
        ir_registered: false,
        depths: vec![16],
        resolutions: vec![900, 1800, 3600, 7200],
        scan_area_mm: None,
        film_window_mm: Some([36.33, 25.]),
        has_preview_option: false,
        exposure_option: None,
        holder: HolderKind::ManualAdvance,
        streaming_progress: false,
        recommended_dpi: Some(3600),
        neutralise: vec![],
        buttons: vec![],
    };
    let other = DeviceCapabilities { device_name: "test:1".into(), vendor: "Test".into(), model: "Other".into(), ..plustek.clone() };
    win.imp().choose_requested.set(true);
    win.handle_scan_event(ScanEvent::DeviceList(vec![other, plustek]));
    assert_eq!(*win.imp().scanner_name.borrow(), "Plustek OpticFilm 8200i");
    let dialog = gtk::Window::list_toplevels().into_iter().filter_map(|w| w.downcast::<adw::MessageDialog>().ok()).find(|w| w.is_visible()).unwrap();
    assert_eq!(find(&dialog, &|_: &gtk::DropDown| true).unwrap().selected(), 1);
    find(&dialog, &|_: &gtk::CheckButton| true).unwrap().set_active(true);
    snapshot(&dialog, "scanner");
    dialog.response("use");
    assert_eq!(win.scan_dpi(), 3600);
    assert_eq!(win.preview_dpi(), 900);
    assert!(win.imp().manual_advance.get() && win.imp().device_ir.get());
}
