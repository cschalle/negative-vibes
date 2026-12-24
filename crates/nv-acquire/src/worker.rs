use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::PathBuf;

use async_channel::{Receiver, Sender};
use nv_device::{AcquisitionPlan, DeviceCapabilities, IrStyle, Quirks, plan::OptionSetting};
use nv_sane::{ScannerBackend, ScannerHandle, Session, parameters::FrameFormat};

use crate::event::{ScanEvent, WorkerCmd};
use crate::frame::FrameMeta;
use crate::passes::{self, Accumulator, Layout, PassPlan};

const READ_BUF: usize = 65536;

/// Owns the SANE worker thread.
///
/// Create with `AcquireWorker::spawn`.  All SANE calls happen on that thread.
pub struct AcquireWorker {
    cmd_tx: Sender<WorkerCmd>,
    pub evt_rx: Receiver<ScanEvent>,
    /// Joined on drop; see the `Drop` impl.
    thread: Option<std::thread::JoinHandle<()>>,
}

impl AcquireWorker {
    /// Spawn the worker thread.  `quirks_path` is the path to `devices.toml`.
    pub fn spawn(quirks_path: PathBuf) -> Self {
        let (cmd_tx, cmd_rx) = async_channel::unbounded::<WorkerCmd>();
        // Backpressure during a slow redraw keeps a second copy of a large
        // scan out of the queue. Normal reads are 64 KiB, merged chunks 256 KiB.
        let (evt_tx, evt_rx) = async_channel::bounded::<ScanEvent>(32);

        let thread =
            std::thread::Builder::new().name("nv-sane-worker".to_owned()).spawn(move || run_worker(cmd_rx, evt_tx, quirks_path)).expect("failed to spawn SANE worker thread");

        Self { cmd_tx, evt_rx, thread: Some(thread) }
    }

    pub fn probe(&self) {
        let _ = self.cmd_tx.send_blocking(WorkerCmd::Probe);
    }

    /// Let the user choose scanners (the portal's dialog), then probe. `parent_window` is a
    /// window identifier for the dialog, or empty.
    pub fn select_scanners(&self, parent_window: String) {
        let _ = self.cmd_tx.send_blocking(WorkerCmd::SelectScanners { parent_window });
    }

    pub fn start_scan(&self, device_name: String, resolution_dpi: u32, with_ir: bool, area: Option<[f64; 4]>) {
        self.start_scan_with(device_name, resolution_dpi, with_ir, area, PassPlan::SINGLE);
    }

    /// [`start_scan`](Self::start_scan) with several passes over the frame.
    pub fn start_scan_with(&self, device_name: String, resolution_dpi: u32, with_ir: bool, area: Option<[f64; 4]>, passes: PassPlan) {
        let _ = self.cmd_tx.send_blocking(WorkerCmd::StartScan { device_name, resolution_dpi, with_ir, area, passes });
    }

    pub fn cancel(&self) {
        let _ = self.cmd_tx.send_blocking(WorkerCmd::Cancel);
    }

    /// Watch `device_name`'s front-panel buttons, reporting each press as
    /// [`ScanEvent::ButtonPressed`]. Watching holds the scanner open, so other
    /// programs cannot use it meanwhile; stop with [`stop_watching`](Self::stop_watching).
    pub fn watch_buttons(&self, device_name: String) {
        let _ = self.cmd_tx.send_blocking(WorkerCmd::WatchButtons { device_name: Some(device_name) });
    }

    /// Stop watching and let the scanner go.
    pub fn stop_watching(&self) {
        let _ = self.cmd_tx.send_blocking(WorkerCmd::WatchButtons { device_name: None });
    }

    pub fn quit(&self) {
        let _ = self.cmd_tx.send_blocking(WorkerCmd::Quit);
    }
}

impl Drop for AcquireWorker {
    /// Stop the worker and wait for it to finish.
    ///
    /// The worker owns the SANE session, so `sane_exit` (which unloads the backend
    /// libraries) runs on its thread when it ends. If the process were allowed to
    /// exit first, the C library's exit-time teardown would race that unloading and
    /// abort inside some backend's destructor. A running scan treats `Quit` as a
    /// cancel, so this does not wait for the scan to complete.
    fn drop(&mut self) {
        let _ = self.cmd_tx.send_blocking(WorkerCmd::Quit);
        // Release a sender blocked on a full queue before waiting for it.
        self.evt_rx.close();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[test]
fn drop_releases_a_worker_with_a_full_event_queue() {
    let (cmd_tx, cmd_rx) = async_channel::unbounded();
    let (events, evt_rx) = async_channel::bounded(1);
    events.try_send(ScanEvent::ScanDone).unwrap();
    let receiver = evt_rx.clone();
    drop(AcquireWorker { cmd_tx, evt_rx, thread: None });
    assert!(matches!(cmd_rx.try_recv(), Ok(WorkerCmd::Quit)));
    assert!(matches!(events.try_send(ScanEvent::Cancelled), Err(async_channel::TrySendError::Closed(_))));
    assert!(matches!(receiver.try_recv(), Ok(ScanEvent::ScanDone)));
}

// ── Worker thread ─────────────────────────────────────────────────────────────

// Scanning and button polling share one SANE thread. While reading, honour
// Stop immediately and keep unrelated commands in order for the idle loop.
// In particular, swallowing Quit here would make Drop wait forever.
struct Commands {
    incoming: Receiver<WorkerCmd>,
    deferred: RefCell<VecDeque<WorkerCmd>>,
}

impl Commands {
    fn new(incoming: Receiver<WorkerCmd>) -> Self {
        Self { incoming, deferred: RefCell::default() }
    }

    fn cancellation_requested(&self) -> bool {
        while let Ok(cmd) = self.incoming.try_recv() {
            match cmd {
                WorkerCmd::Quit => {
                    self.deferred.borrow_mut().clear();
                    self.deferred.borrow_mut().push_front(WorkerCmd::Quit);
                    return true;
                }
                WorkerCmd::Cancel => return true,
                event => self.deferred.borrow_mut().push_back(event),
            }
        }
        false
    }
}

fn run_worker(cmd_rx: Receiver<WorkerCmd>, evt_tx: Sender<ScanEvent>, quirks_path: PathBuf) {
    let quirks = Quirks::load(&quirks_path);

    let session = match make_backend() {
        Ok(s) => s,
        Err(e) => {
            let _ = evt_tx.send_blocking(ScanEvent::Error(e));
            return;
        }
    };
    let session: &dyn ScannerBackend = session.as_ref();

    let commands = Commands::new(cmd_rx);

    // Set while the front-panel buttons are being watched, which means this
    // thread is holding the scanner open. Every other operation needs the
    // scanner to itself, so each one suspends the watch and resumes it after.
    let mut watch: Option<Watch> = None;

    // The loop ends when the channel closes.
    loop {
        // Waiting for a command is a blocking receive, except while watching:
        // then the loop has to come back around to poll the buttons, so it
        // takes what is there and sleeps if nothing is.
        let cmd = if let Some(next) = commands.deferred.borrow_mut().pop_front() {
            Some(next)
        } else if watch.is_some() {
            match commands.incoming.try_recv() {
                Ok(c) => Some(c),
                Err(async_channel::TryRecvError::Empty) => None,
                Err(async_channel::TryRecvError::Closed) => break,
            }
        } else {
            match commands.incoming.recv_blocking() {
                Ok(c) => Some(c),
                Err(_) => break,
            }
        };

        let Some(cmd) = cmd else {
            // Nothing to do but watch. The slice is shorter than the poll
            // interval so a command that arrives meanwhile is not left
            // waiting half a second for the UI's Scan button to respond.
            if let Some(w) = watch.as_mut()
                && w.due()
                && let Err(e) = w.poll(&evt_tx)
            {
                eprintln!("nv-acquire: button watch stopped: {e}");
                watch = None;
            }
            std::thread::sleep(WATCH_SLICE);
            continue;
        };

        match cmd {
            WorkerCmd::Quit => break,

            WorkerCmd::Probe => {
                let resume = watch.take().map(Watch::suspend);
                do_probe(session, &quirks, &evt_tx);
                watch = Watch::resume(session, resume);
            }

            WorkerCmd::SelectScanners { parent_window } => {
                let resume = watch.take().map(Watch::suspend);
                // With libsane this changes nothing. With the portal it is the user's choice of
                // scanners, which a probe then lists.
                if let Err(e) = session.select_devices(&parent_window) {
                    let _ = evt_tx.send_blocking(ScanEvent::Error(format!("select scanners: {e}")));
                }
                do_probe(session, &quirks, &evt_tx);
                watch = Watch::resume(session, resume);
            }

            WorkerCmd::StartScan { device_name, resolution_dpi, with_ir, area, passes } => {
                // The scan opens its own handle, and the backend allows one at
                // a time, so the watch has to let go first -- and `suspend`
                // rather than `take` alone, because a taken Watch bound to a
                // local would keep the handle open for the whole scan.
                let resume = watch.take().map(Watch::suspend);
                do_scan(session, &quirks, &evt_tx, &commands, &device_name, resolution_dpi, with_ir, area, passes);
                watch = Watch::resume(session, resume);
            }

            WorkerCmd::Cancel => {} // Idle. Do not cancel a future scan.

            WorkerCmd::WatchButtons { device_name } => {
                watch = match device_name {
                    // Already watching that device: leave the open handle be,
                    // so a repeated request is not a close and reopen.
                    Some(name) if watch.as_ref().is_some_and(|w| w.device_name == name) => watch,
                    Some(name) => {
                        drop(watch.take());
                        Watch::start(session, name)
                    }
                    None => None,
                };
            }
        }
    }
}

/// Open a scanner that may still be letting go of the previous handle.
///
/// Closing a handle returns before the driver has released the USB device (the 8200i parks its
/// carriage first), so an open right after a preview, or after the button watch resumes, can be
/// answered with SANE_STATUS_DEVICE_BUSY. That passes within a few seconds; anything else fails
/// at once.
fn open_retrying(session: &dyn ScannerBackend, name: &str) -> nv_sane::Result<Box<dyn ScannerHandle>> {
    const BUSY: u32 = 3; // SANE_STATUS_DEVICE_BUSY
    let mut waited = std::time::Duration::ZERO;
    loop {
        match session.open(name) {
            Err(nv_sane::SaneError::Status { code: BUSY, .. }) if waited < std::time::Duration::from_secs(8) => {
                let step = std::time::Duration::from_millis(500);
                std::thread::sleep(step);
                waited += step;
            }
            other => return other,
        }
    }
}

/// How long the loop sleeps between turns while watching buttons. Shorter than
/// [`WATCH_INTERVAL`] so a command does not wait for a whole poll period.
const WATCH_SLICE: std::time::Duration = std::time::Duration::from_millis(100);

/// How often the buttons are polled. The scanner queues a press until it is
/// read, so this rate decides how soon a press is noticed, never whether it is
/// noticed at all.
const WATCH_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

/// An open scanner whose sensor options are being polled.
struct Watch {
    device_name: String,
    handle: Box<dyn ScannerHandle>,
    /// The sensor options to read, and the button each one reports.
    sensors: Vec<(crate::event::ScanButton, nv_sane::OptionDescriptor)>,
    /// The backend reports presses itself (the portal), so the sensors are only evidence that the
    /// scanner has buttons and are not read.
    events: bool,
    last_poll: std::time::Instant,
}

impl Watch {
    /// Open `device_name` and find its button sensors. `None` if it cannot be
    /// opened or reports no button we act on, so the caller simply does not watch.
    fn start(session: &dyn ScannerBackend, device_name: String) -> Option<Self> {
        let handle = match open_retrying(session, &device_name) {
            Ok(h) => h,
            Err(e) => {
                eprintln!("nv-acquire: cannot watch buttons on {device_name}: {e}");
                return None;
            }
        };

        let sensors: Vec<_> = handle
            .all_options()
            .unwrap_or_default()
            .into_iter()
            .filter(|d| d.is_hardware_select() && d.is_soft_detect() && d.is_active())
            .filter_map(|d| crate::event::ScanButton::from_option_name(&d.name).map(|b| (b, d)))
            .collect();

        if sensors.is_empty() {
            return None;
        }

        let events = handle.reports_button_events();
        Some(Self { device_name, handle, sensors, events, last_poll: std::time::Instant::now() })
    }

    /// Close the scanner, keeping only what it takes to start watching again.
    ///
    /// Dropping the handle is the whole point, and it has to happen before the
    /// operation that needs the scanner: one SANE handle at a time, so a watch
    /// still holding one turns the next `sane_open` into SANE_STATUS_DEVICE_BUSY.
    /// Returning the name by value is what forces the rest of `self` to drop here.
    fn suspend(self) -> String {
        self.device_name
    }

    /// Start watching again after the operation that needed the scanner.
    ///
    /// A press made while the watch was down is not carried over: the
    /// intervening `sane_open` discards what the scanner had queued. That
    /// matches what the app does with a press during a scan anyway, which is
    /// to ignore it rather than start a second scan once the first ends.
    fn resume(session: &dyn ScannerBackend, device_name: Option<String>) -> Option<Self> {
        Self::start(session, device_name?)
    }

    fn due(&self) -> bool {
        self.last_poll.elapsed() >= WATCH_INTERVAL
    }

    /// Read each sensor once and report the presses.
    ///
    /// Reading a sensor consumes the press, so every `true` has to be turned
    /// into an event here; there is no second chance to ask.
    fn poll(&mut self, evt_tx: &Sender<ScanEvent>) -> Result<(), nv_sane::SaneError> {
        self.last_poll = std::time::Instant::now();

        if self.events {
            while let Some(press) = self.handle.next_button(std::time::Duration::ZERO) {
                if let Some(button) = crate::event::ScanButton::from_option_name(&press.option) {
                    let _ = evt_tx.send_blocking(ScanEvent::ButtonPressed(button));
                }
            }
            return Ok(());
        }

        for (button, desc) in &self.sensors {
            if let nv_sane::OptionValue::Bool(true) = self.handle.get_option(desc)? {
                let _ = evt_tx.send_blocking(ScanEvent::ButtonPressed(*button));
            }
        }
        Ok(())
    }
}

/// libsane in this process, or the scanner portal when `NV_SCANNER_BACKEND=portal`
/// (and the crate is built with the `portal` feature). `NV_PORTAL_BUS_NAME` names the
/// portal; it defaults to the desktop's own, and the prototype service is reached by naming it.
pub fn make_backend() -> Result<Box<dyn ScannerBackend>, String> {
    if std::env::var("NV_SCANNER_BACKEND").as_deref() == Ok("portal") {
        #[cfg(feature = "portal")]
        {
            let bus = std::env::var("NV_PORTAL_BUS_NAME").unwrap_or_else(|_| nv_sane_portal::PORTAL_BUS_NAME.to_owned());
            return nv_sane_portal::PortalBackend::connect(&bus).map(|b| Box::new(b) as Box<dyn ScannerBackend>).map_err(|e| format!("scanner portal: {e}"));
        }
        #[cfg(not(feature = "portal"))]
        return Err("NV_SCANNER_BACKEND=portal, but this build has no portal support (build with --features portal)".to_owned());
    }
    Session::new().map(|s| Box::new(s) as Box<dyn ScannerBackend>).map_err(|e| format!("sane_init failed: {e}"))
}

fn do_probe(session: &dyn ScannerBackend, quirks: &Quirks, evt_tx: &Sender<ScanEvent>) {
    let devices = match session.get_devices(true) {
        Ok(d) => d,
        Err(e) => {
            let _ = evt_tx.send_blocking(ScanEvent::Error(format!("sane_get_devices: {e}")));
            return;
        }
    };

    let mut caps_list = Vec::new();
    let mut unreachable = Vec::new();

    for dev in &devices {
        // Only the GL128 is served by plustek8200i. Do not open it twice:
        // the competing genesys probe can reset this particular USB device.
        if dev.backend == "genesys"
            && let Some(address) = dev.name.strip_prefix("genesys:libusb:")
            && devices.iter().any(|other| other.name.strip_prefix("plustek8200i:libusb:") == Some(address))
        {
            continue;
        }
        // Skip webcams, which cannot scan film. libsane also types them "virtual device", as it
        // does its own test backend, so that type is dropped too unless NV_SANE_ALLOW_VIRTUAL
        // is set (for testing against SANE's `test` backend). The portal says `other` for both in
        // its own words, and it leaves webcams out itself.
        let kind = dev.kind.to_lowercase();
        let virtual_device = (kind.contains("virtual") || kind == "other") && std::env::var_os("NV_SANE_ALLOW_VIRTUAL").is_none();
        if dev.is_webcam() || virtual_device {
            eprintln!("nv-acquire: skipping non-scanner device '{}' (type: {})", dev.name, dev.kind);
            continue;
        }

        let handle = match session.open(&dev.name) {
            Ok(h) => h,
            Err(e) => {
                eprintln!("nv-acquire: could not open {}: {e}", dev.name);
                unreachable.push(format!("{} {}", dev.vendor, dev.model).trim().to_owned());
                continue;
            }
        };

        let qk = quirks.find(&dev.backend, &dev.model);
        match DeviceCapabilities::detect(&dev.name, &dev.vendor, &dev.model, &handle, qk) {
            Ok(caps) => caps_list.push(caps),
            Err(e) => {
                eprintln!("nv-acquire: capability detect failed for {}: {e}", dev.name);
                unreachable.push(format!("{} {}", dev.vendor, dev.model).trim().to_owned());
            }
        }
        // handle is dropped here → sane_close
    }

    // Allowed but not answering is a different page from nothing allowed yet.
    if caps_list.is_empty() && !unreachable.is_empty() {
        let _ = evt_tx.send_blocking(ScanEvent::Unreachable(unreachable));
    }
    let _ = evt_tx.send_blocking(ScanEvent::DeviceList(caps_list));
}

fn do_scan(
    session: &dyn ScannerBackend,
    quirks: &Quirks,
    evt_tx: &Sender<ScanEvent>,
    commands: &Commands,
    device_name: &str,
    resolution_dpi: u32,
    with_ir: bool,
    area: Option<[f64; 4]>,
    passes: PassPlan,
) {
    if commands.cancellation_requested() {
        let _ = evt_tx.send_blocking(ScanEvent::Cancelled);
        return;
    }

    let handle = match open_retrying(session, device_name) {
        Ok(h) => h,
        Err(e) => {
            let _ = evt_tx.send_blocking(ScanEvent::Error(format!("sane_open: {e}")));
            return;
        }
    };

    // Detect capabilities again so we can apply the plan.
    let dev_info = session.get_devices(true).unwrap_or_default();
    let dev = dev_info.iter().find(|d| d.name == device_name);
    let (vendor, model) = dev.map(|d| (d.vendor.as_str(), d.model.as_str())).unwrap_or(("", ""));

    // Not parsed from device_name: through the portal that is an opaque id.
    let backend = dev.map_or_else(|| nv_device::quirks::backend_name(device_name), |d| d.backend.as_str());
    let qk = quirks.find(backend, model);
    let caps = match DeviceCapabilities::detect(device_name, vendor, model, &handle, qk) {
        Ok(c) => c,
        Err(e) => {
            let _ = evt_tx.send_blocking(ScanEvent::Error(format!("capability detect: {e}")));
            return;
        }
    };

    let plan = AcquisitionPlan::scan(&caps, resolution_dpi, with_ir);

    // Apply options from the plan.
    if let Err(e) = apply_plan_options(&handle, &plan) {
        let _ = evt_tx.send_blocking(ScanEvent::Error(format!("apply options: {e}")));
        return;
    }

    if let Some(area) = area
        && let Err(e) = apply_area(&handle, area)
    {
        let _ = evt_tx.send_blocking(ScanEvent::Error(format!("set scan area: {e}")));
        return;
    }

    // Emit device ready.
    let _ = evt_tx.send_blocking(ScanEvent::DeviceReady { caps: Box::new(caps.clone()) });

    let separate_ir = with_ir && caps.ir == IrStyle::SeparateScan;
    let ir_follows = with_ir && matches!(caps.ir, IrStyle::MultiFrame | IrStyle::Rgbi);

    let passes = passes.normalised();
    if !passes.is_single() {
        let exposure = caps.exposure_option.clone().filter(|n| n.starts_with("exposure"));
        if passes.long_exposure.is_some() && exposure.is_none() {
            let _ = evt_tx.send_blocking(ScanEvent::Error("This scanner has no exposure control, so a long exposure cannot be added. Use several samples instead.".into()));
            return;
        }
        let ctx = MultiCtx { evt_tx, commands, ir_follows, exposure_option: exposure, passes };
        if !do_multi_pass(&handle, &ctx) {
            return;
        }
    } else if !stream_colour(&handle, evt_tx, commands, ir_follows) {
        return;
    }

    if separate_ir {
        let mut infrared = plan;
        if let Some(source) = caps.ir_source_value {
            infrared.options = vec![("source".into(), OptionSetting::String(source))];
            infrared.mode = if qk.is_some_and(|q| q.ir_via_rgb) { "Color" } else { "Gray" }.into();
        } else {
            infrared.mode = "Infrared".into();
        }
        let result = scan_infrared(&handle, &infrared, area, evt_tx, commands);
        handle.cancel();
        if let Err(error) = result {
            match error {
                ReadError::Cancelled => {
                    let _ = evt_tx.send_blocking(ScanEvent::Cancelled);
                    return;
                }
                ReadError::Failed(message) => {
                    let _ = evt_tx.send_blocking(ScanEvent::InfraredUnavailable(message));
                }
            }
        }
    }
    let _ = evt_tx.send_blocking(ScanEvent::ScanDone);
}

/// Stream one acquisition, including any additional frames from the same start sequence.
fn stream_colour(handle: &dyn ScannerHandle, evt_tx: &Sender<ScanEvent>, commands: &Commands, ir_follows: bool) -> bool {
    // Scan all frames.
    let mut frame_index = 0u32;
    loop {
        if commands.cancellation_requested() {
            handle.cancel();
            let _ = evt_tx.send_blocking(ScanEvent::Cancelled);
            return false;
        }

        if let Err(e) = handle.start() {
            let _ = evt_tx.send_blocking(ScanEvent::Error(format!("Could not start scan: {e}\nCheck that the scanner lid is closed and film is loaded.")));
            return false;
        }

        let params = match handle.get_parameters() {
            Ok(p) => p,
            Err(e) => {
                let _ = evt_tx.send_blocking(ScanEvent::Error(format!("sane_get_parameters: {e}")));
                return false;
            }
        };

        let meta = FrameMeta {
            format: params.format.clone(),
            width_px: params.pixels_per_line as u32,
            height_px: params.lines.map(|l| l as u32),
            bytes_per_line: params.bytes_per_line,
            depth: params.depth,
            is_last: params.last_frame,
        };

        if frame_index > 0 && ir_follows && matches!(meta.format, FrameFormat::Gray) {
            let _ = evt_tx.send_blocking(ScanEvent::IrFrameStarted { width_px: meta.width_px, height_px: meta.height_px, bytes_per_line: meta.bytes_per_line, depth: meta.depth });
        }

        if frame_index == 0 {
            eprintln!("nv-acquire: scan parameters: {}×{:?} depth={} ch={} bytes_per_line={}", meta.width_px, meta.height_px, meta.depth, meta.channels(), meta.bytes_per_line);
            let _ = evt_tx.send_blocking(ScanEvent::ScanStarted {
                width_px: meta.width_px,
                height_px: meta.height_px,
                bytes_per_line: meta.bytes_per_line,
                depth: meta.depth,
                channels: meta.channels(),
            });
        }

        // Read the frame.
        let mut sink = |offset: usize, data: &[u8]| {
            let _ = evt_tx.send_blocking(ScanEvent::DataChunk { offset, data: data.to_vec() });
        };
        let mut progress = |f: f32| {
            let _ = evt_tx.send_blocking(ScanEvent::Progress(f));
        };
        if let Err(error) = read_frame(handle, &meta, commands, &mut sink, &mut progress) {
            let _ = evt_tx.send_blocking(error.event());
            return false;
        }

        // Report frame completion.
        let is_ir_frame = matches!(params.format, FrameFormat::Gray | FrameFormat::Rgbi) && frame_index > 0;

        if is_ir_frame {
            let _ = evt_tx.send_blocking(ScanEvent::IrFrameDone);
        } else if ir_follows && !params.last_frame {
            let _ = evt_tx.send_blocking(ScanEvent::ColorFrameDone);
        }

        if params.last_frame {
            // As after sane_start: the scan stays open until it is cancelled.
            handle.cancel();
            break;
        }

        // Handle three-pass (Red/Green/Blue separate) — those have last_frame=false on
        // the first two; each pass needs another sane_start.
        frame_index += 1;
    }

    true
}

#[derive(Debug)]
enum ReadError {
    Cancelled,
    Failed(String),
}

impl From<nv_sane::SaneError> for ReadError {
    fn from(error: nv_sane::SaneError) -> Self {
        Self::Failed(error.to_string())
    }
}

impl ReadError {
    fn event(self) -> ScanEvent {
        match self {
            Self::Cancelled => ScanEvent::Cancelled,
            Self::Failed(message) => ScanEvent::Error(message),
        }
    }
}

/// A separate lamp pass uses the same sampling and area. Switching source on
/// Genesys resets geometry and depth, so apply the full plan again.
fn scan_infrared(handle: &dyn ScannerHandle, plan: &AcquisitionPlan, area: Option<[f64; 4]>, evt_tx: &Sender<ScanEvent>, commands: &Commands) -> Result<(), ReadError> {
    let _ = evt_tx.send_blocking(ScanEvent::ColorFrameDone);
    check_cancelled(handle, commands)?;
    apply_plan_options(handle, plan)?;
    if let Some(area) = area {
        apply_area(handle, area).map_err(ReadError::Failed)?;
    }
    // Color describes the transport, not the lamp. Never treat a second
    // visible-light pass as IR if a driver ignored or reset the source.
    let rgb_ir = plan.mode == "Color";
    if rgb_ir {
        let expected = plan.options.iter().find_map(|(name, value)| match value {
            OptionSetting::String(s) if name == "source" => Some(s),
            _ => None,
        });
        let source = handle.all_options()?.into_iter().find(|opt| opt.name == "source");
        let actual = source.map(|opt| handle.get_option(&opt)).transpose()?;
        if !matches!(actual, Some(nv_sane::OptionValue::String(s)) if Some(&s) == expected) {
            return Err(ReadError::Failed("The scanner did not switch to the infrared source".into()));
        }
    }
    check_cancelled(handle, commands)?;
    handle.start()?;
    let p = handle.get_parameters()?;
    let extract = rgb_ir && p.format == FrameFormat::Rgb;
    if (!extract && p.format != FrameFormat::Gray) || !p.last_frame || !matches!(p.depth, 8 | 16) || p.pixels_per_line == 0 {
        return Err(ReadError::Failed("Unexpected infrared frame format".into()));
    }
    let sample = usize::from(p.depth / 8);
    let stride = p.pixels_per_line * sample;
    if p.bytes_per_line < stride * usize::from(p.format.channels()) {
        return Err(ReadError::Failed("Invalid infrared row length".into()));
    }
    let meta =
        FrameMeta { format: p.format, width_px: p.pixels_per_line as u32, height_px: p.lines.map(|h| h as u32), bytes_per_line: p.bytes_per_line, depth: p.depth, is_last: true };
    let bytes_per_line = if extract { stride } else { p.bytes_per_line };
    let _ = evt_tx.send_blocking(ScanEvent::IrFrameStarted { width_px: meta.width_px, height_px: meta.height_px, bytes_per_line, depth: meta.depth });
    let mut row = Vec::new();
    let mut written = 0;
    let mut sink = |offset, data: &[u8]| {
        if extract {
            // SANE reads can split a sample or include row padding. Keep at
            // most one partial row instead of a second full-size RGB scan.
            row.extend_from_slice(data);
            let mut rows = row.chunks_exact(p.bytes_per_line);
            let mut plane = Vec::with_capacity(rows.len() * stride);
            for line in &mut rows {
                // The green line is the middle of the three CCD lines and
                // the default grey sensor. Preserve the native sample bytes.
                for pixel in line[..3 * stride].chunks_exact(3 * sample) {
                    plane.extend_from_slice(&pixel[sample..2 * sample]);
                }
            }
            if !plane.is_empty() {
                let consumed = row.len() - rows.remainder().len();
                row.drain(..consumed);
                let offset = written;
                written += plane.len();
                let _ = evt_tx.send_blocking(ScanEvent::DataChunk { offset, data: plane });
            }
        } else {
            let _ = evt_tx.send_blocking(ScanEvent::DataChunk { offset, data: data.to_vec() });
        }
    };
    let mut progress = |f| {
        let _ = evt_tx.send_blocking(ScanEvent::Progress(f));
    };
    read_frame(handle, &meta, commands, &mut sink, &mut progress)?;
    let _ = evt_tx.send_blocking(ScanEvent::IrFrameDone);
    Ok(())
}

fn check_cancelled(handle: &dyn ScannerHandle, commands: &Commands) -> Result<(), ReadError> {
    if commands.cancellation_requested() {
        handle.cancel();
        return Err(ReadError::Cancelled);
    }
    Ok(())
}

/// Read a single SANE frame, handing each chunk (with its byte offset) to
/// `sink` and the fraction done to `progress`.
fn read_frame(handle: &dyn ScannerHandle, meta: &FrameMeta, commands: &Commands, sink: &mut dyn FnMut(usize, &[u8]), progress: &mut dyn FnMut(f32)) -> Result<(), ReadError> {
    let mut buf = vec![0u8; READ_BUF];
    let mut offset = 0usize;
    let total = meta.bytes_total();

    loop {
        check_cancelled(handle, commands)?;
        let n = handle.read(&mut buf)?;
        if n == 0 {
            break;
        }
        if n > buf.len() || total.is_some_and(|size| offset.saturating_add(n) > size) {
            handle.cancel();
            return Err(ReadError::Failed("Scanner returned more data than expected".into()));
        }
        sink(offset, &buf[..n]);
        offset += n;

        if let Some(total) = total
            && total > 0
        {
            progress(offset as f32 / total as f32);
        }
    }

    if offset == 0 || !offset.is_multiple_of(meta.bytes_per_line.max(1)) || total.is_some_and(|size| offset != size) {
        handle.cancel();
        return Err(ReadError::Failed(format!("Scanner returned an incomplete frame ({offset} bytes)")));
    }
    Ok(())
}

// ── Several passes over one frame ─────────────────────────────────────────────

struct MultiCtx<'a> {
    evt_tx: &'a Sender<ScanEvent>,
    commands: &'a Commands,
    ir_follows: bool,
    exposure_option: Option<String>,
    passes: PassPlan,
}

/// What one pass delivered.
struct PassData {
    colour: Vec<u8>,
    colour_layout: Layout,
    ir: Option<(Vec<u8>, Layout)>,
}

/// Scan the frame once, keeping the bytes instead of streaming them.
/// `fraction` maps the pass's own progress into the whole job's.
fn collect_pass(handle: &dyn ScannerHandle, ctx: &MultiCtx, fraction: &dyn Fn(f32) -> f32) -> Result<PassData, bool> {
    let mut colour: Option<(Vec<u8>, Layout)> = None;
    let mut ir: Option<(Vec<u8>, Layout)> = None;
    let mut frame_index = 0;
    loop {
        if ctx.commands.cancellation_requested() {
            handle.cancel();
            return Err(true);
        }
        if let Err(e) = handle.start() {
            let _ = ctx.evt_tx.send_blocking(ScanEvent::Error(format!("Could not start scan: {e}\nCheck that the scanner lid is closed and film is loaded.")));
            return Err(false);
        }
        let params = match handle.get_parameters() {
            Ok(p) => p,
            Err(e) => {
                let _ = ctx.evt_tx.send_blocking(ScanEvent::Error(format!("sane_get_parameters: {e}")));
                return Err(false);
            }
        };
        let (Some(h), channels) = (params.lines, params.format.channels()) else {
            let _ = ctx.evt_tx.send_blocking(ScanEvent::Error("Several passes need a scanner that reports the frame height up front.".into()));
            return Err(false);
        };
        let meta = FrameMeta {
            format: params.format.clone(),
            width_px: params.pixels_per_line as u32,
            height_px: Some(h as u32),
            bytes_per_line: params.bytes_per_line,
            depth: params.depth,
            is_last: params.last_frame,
        };
        let layout = Layout { width: meta.width_px as usize, height: h, channels: channels as usize, depth: meta.depth, bytes_per_line: meta.bytes_per_line };
        let mut data = vec![0u8; meta.bytes_per_line * h];
        let mut sink = |offset: usize, chunk: &[u8]| {
            let end = (offset + chunk.len()).min(data.len());
            if offset < end {
                data[offset..end].copy_from_slice(&chunk[..end - offset]);
            }
        };
        let mut progress = |f: f32| {
            let _ = ctx.evt_tx.send_blocking(ScanEvent::Progress(fraction(f)));
        };
        if let Err(error) = read_frame(handle, &meta, ctx.commands, &mut sink, &mut progress) {
            let _ = ctx.evt_tx.send_blocking(error.event());
            return Err(false);
        }
        if frame_index > 0 && ctx.ir_follows && matches!(meta.format, FrameFormat::Gray) {
            ir = Some((data, layout));
        } else if colour.is_none() {
            colour = Some((data, layout));
        }
        if params.last_frame {
            // The scan is over: options can only be changed once the handle is idle again.
            handle.cancel();
            break;
        }
        frame_index += 1;
    }
    let Some((colour, colour_layout)) = colour else {
        let _ = ctx.evt_tx.send_blocking(ScanEvent::Error("The scanner delivered no picture.".into()));
        return Err(false);
    };
    Ok(PassData { colour, colour_layout, ir })
}

/// N samples at the normal exposure, and the same at a long one if asked;
/// lined up, averaged, merged, and sent on as if it were one scan.
fn do_multi_pass(handle: &dyn ScannerHandle, ctx: &MultiCtx) -> bool {
    use nv_sane::OptionValue;
    let plan = ctx.passes;
    let total = plan.total_scans();
    let samples = plan.samples as u32;
    let set_exposure = |e: f32| -> Result<(), String> {
        match &ctx.exposure_option {
            Some(name) => handle.set_option_by_name(name, &OptionValue::Fixed(e as f64)).map(|_| ()).map_err(|e| format!("{name}: {e}")),
            None => Ok(()),
        }
    };

    let mut short: Option<Accumulator> = None;
    let mut long: Option<Accumulator> = None;
    let mut ir_acc: Option<Accumulator> = None;
    let mut first_layout: Option<Layout> = None;

    for index in 0..total {
        let is_long = index >= samples;
        let exposure = if is_long { plan.long_exposure.unwrap_or(1.0) } else { 1.0 };
        if (index == 0 || index == samples)
            && let Err(e) = set_exposure(exposure)
        {
            let _ = ctx.evt_tx.send_blocking(ScanEvent::Error(format!("exposure: {e}")));
            return false;
        }
        let _ = ctx.evt_tx.send_blocking(ScanEvent::PassStarted { index, total, exposure });
        let fraction = move |f: f32| (index as f32 + f) / total as f32 * 0.95;
        let pass = match collect_pass(handle, ctx, &fraction) {
            Ok(p) => p,
            Err(was_cancelled) => {
                if was_cancelled {
                    let _ = ctx.evt_tx.send_blocking(ScanEvent::Cancelled);
                }
                return false;
            }
        };
        let layout = *first_layout.get_or_insert(pass.colour_layout);
        if pass.colour_layout != layout {
            let _ = ctx.evt_tx.send_blocking(ScanEvent::Error("The passes came out different sizes; try again.".into()));
            return false;
        }
        let shift = if is_long {
            let acc = long.get_or_insert_with(|| short.as_ref().map(|s| s.linked(plan.max_offset)).unwrap_or_else(|| Accumulator::new(layout, plan.max_offset)));
            acc.add(&pass.colour)
        } else {
            let acc = short.get_or_insert_with(|| Accumulator::new(layout, plan.max_offset));
            let shift = acc.add(&pass.colour);
            // The infrared plane comes with the colour it was scanned with and moves with it.
            if let Some((data, l)) = &pass.ir {
                ir_acc.get_or_insert_with(|| Accumulator::new(*l, 0)).add_shifted(data, shift);
            }
            shift
        };
        eprintln!("nv-acquire: pass {} of {total} (exposure {exposure}) moved by ({:.2}, {:.2})", index + 1, shift.0, shift.1);
    }

    let _ = ctx.evt_tx.send_blocking(ScanEvent::Merging);
    let (Some(layout), Some(short)) = (first_layout, short) else { return false };
    let mut flat = short.mean();
    if let Some(dir) = std::env::var_os("NV_DEBUG_PASSES") {
        let dir = std::path::PathBuf::from(dir);
        let dump = |name: &str, v: &[u32]| {
            let mut out = format!("P6\n{} {}\n65535\n", layout.width, layout.height).into_bytes();
            for s in v {
                out.extend((*s as u16).to_be_bytes());
            }
            let _ = std::fs::write(dir.join(name), out);
        };
        dump("dbg-short.pnm", &flat);
        if let Some(l) = &long {
            dump("dbg-long.pnm", &l.mean());
        }
    }
    if let (Some(long), Some(e)) = (&long, plan.long_exposure) {
        flat = passes::merge_exposures(&flat, &long.mean(), layout.channels, e, layout.max_value());
    }
    let bytes = layout.from_flat(&flat);

    let _ = ctx.evt_tx.send_blocking(ScanEvent::ScanStarted {
        width_px: layout.width as u32,
        height_px: Some(layout.height as u32),
        bytes_per_line: layout.bytes_per_line,
        depth: layout.depth,
        channels: layout.channels as u8,
    });
    for (i, chunk) in bytes.chunks(READ_BUF * 4).enumerate() {
        let _ = ctx.evt_tx.send_blocking(ScanEvent::DataChunk { offset: i * READ_BUF * 4, data: chunk.to_vec() });
    }
    if let Some(ir) = ir_acc {
        // The plane has its own size and depth: take them from what was collected.
        let l = ir.layout();
        let ir_bytes = l.from_flat(&ir.mean());
        let _ = ctx.evt_tx.send_blocking(ScanEvent::ColorFrameDone);
        let _ =
            ctx.evt_tx.send_blocking(ScanEvent::IrFrameStarted { width_px: l.width as u32, height_px: Some(l.height as u32), bytes_per_line: l.bytes_per_line, depth: l.depth });
        for (i, chunk) in ir_bytes.chunks(READ_BUF * 4).enumerate() {
            let _ = ctx.evt_tx.send_blocking(ScanEvent::DataChunk { offset: i * READ_BUF * 4, data: chunk.to_vec() });
        }
        let _ = ctx.evt_tx.send_blocking(ScanEvent::IrFrameDone);
    }
    // Leave the scanner as it was found.
    if ctx.exposure_option.is_some() {
        let _ = set_exposure(1.0);
    }
    let _ = ctx.evt_tx.send_blocking(ScanEvent::Progress(1.0));
    true
}

/// Map a fractional sub-area onto a device's `[min, max]` ranges.
///
/// `ranges` is `[x_min, x_max, y_min, y_max]` in the device's unit (mm).
/// Returns `[tl-x, tl-y, br-x, br-y]`, or `None` if the area is empty or
/// reaches outside the window.
pub fn area_to_device(area: [f64; 4], ranges: [f64; 4]) -> Option<[f64; 4]> {
    let [x0, y0, x1, y1] = area;
    if !(0.0..=1.0).contains(&x0) || !(0.0..=1.0).contains(&y0) || !(0.0..=1.0).contains(&x1) || !(0.0..=1.0).contains(&y1) || x1 <= x0 || y1 <= y0 {
        return None;
    }
    let [xmin, xmax, ymin, ymax] = ranges;
    let (w, h) = (xmax - xmin, ymax - ymin);
    Some([xmin + x0 * w, ymin + y0 * h, xmin + x1 * w, ymin + y1 * h])
}

fn apply_area(handle: &dyn ScannerHandle, area: [f64; 4]) -> Result<(), String> {
    use nv_sane::{OptionConstraint, OptionValue};

    let range_of = |name: &str| -> Result<(f64, f64), String> {
        let opts = handle.all_options().map_err(|e| e.to_string())?;
        match opts.into_iter().find(|d| d.name == name) {
            Some(d) => match d.constraint {
                OptionConstraint::Range { min, max, .. } => Ok((min, max)),
                _ => Err(format!("option {name} has no range")),
            },
            None => Err(format!("device has no {name} option")),
        }
    };

    let (xmin, xmax) = range_of("tl-x")?;
    let (ymin, ymax) = range_of("tl-y")?;
    let [tlx, tly, brx, bry] = area_to_device(area, [xmin, xmax, ymin, ymax]).ok_or_else(|| format!("invalid scan area {area:?}"))?;

    // Top-left first: the bottom-right values are always beyond it.
    for (name, v) in [("tl-x", tlx), ("tl-y", tly), ("br-x", brx), ("br-y", bry)] {
        handle.set_option_by_name(name, &OptionValue::Fixed(v)).map_err(|e| format!("{name}: {e}"))?;
    }
    eprintln!("nv-acquire: scan area {tlx:.2},{tly:.2} – {brx:.2},{bry:.2} mm");
    Ok(())
}

fn apply_plan_options(handle: &dyn ScannerHandle, plan: &AcquisitionPlan) -> nv_sane::Result<()> {
    use nv_sane::OptionValue;

    for (name, value) in &plan.options {
        let setting = match value {
            OptionSetting::String(value) => OptionValue::String(value.clone()),
            OptionSetting::Bool(value) => OptionValue::Bool(*value),
            OptionSetting::Fixed(value) => OptionValue::Fixed(*value),
            OptionSetting::Int(value) => OptionValue::Int(*value),
        };
        handle.set_option_by_name(name, &setting)?;
    }

    // mode
    let _ = handle.set_option_by_name("mode", &OptionValue::String(plan.mode.clone()))?;

    // resolution
    let _ = handle.set_option_by_name("resolution", &OptionValue::Int(plan.resolution_dpi as i32))?;

    // With only 16-bit samples available the depth control can be inactive.
    if let Some(depth) = handle.all_options()?.into_iter().find(|d| d.name == "depth" && d.is_active() && d.is_settable()) {
        handle.set_option(&depth, &OptionValue::Int(plan.depth as i32))?;
    }

    // preview
    if plan.preview_mode {
        let _ = handle.set_option_by_name("preview", &OptionValue::Bool(true))?;
    }

    // neutralise options (e.g. auto-wb, ir-clean on plustek8200i)
    let opts = handle.all_options()?;
    for name in &plan.neutralise {
        if let Some(desc) = opts.iter().find(|d| d.name == *name) {
            let val = match desc.kind {
                nv_sane::OptionKind::Bool => OptionValue::Bool(false),
                nv_sane::OptionKind::Int => OptionValue::Int(0),
                _ => continue,
            };
            let _ = handle.set_option(desc, &val)?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod area_tests {
    use super::area_to_device;

    #[test]
    fn maps_fractions_onto_the_window() {
        let a = area_to_device([0.25, 0.5, 0.75, 1.0], [0.0, 36.5, 0.0, 27.2]).unwrap();
        assert!((a[0] - 9.125).abs() < 1e-9 && (a[1] - 13.6).abs() < 1e-9);
        assert!((a[2] - 27.375).abs() < 1e-9 && (a[3] - 27.2).abs() < 1e-9);
    }

    #[test]
    fn rejects_empty_or_outside_areas() {
        let r = [0.0, 36.5, 0.0, 27.2];
        assert!(area_to_device([0.5, 0.0, 0.5, 1.0], r).is_none());
        assert!(area_to_device([0.6, 0.0, 0.4, 1.0], r).is_none());
        assert!(area_to_device([-0.1, 0.0, 1.0, 1.0], r).is_none());
        assert!(area_to_device([0.0, 0.0, 1.1, 1.0], r).is_none());
    }
}

#[cfg(test)]
mod genesys_tests {
    use super::*;
    use nv_sane::{DeviceInfo, OptionConstraint, OptionDescriptor, OptionKind, OptionUnit, OptionValue, Parameters, SetInfo};
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
    };

    // The GL845 advertises two sources and only 16-bit samples. Its color
    // frame has last_frame=true even when the user requested infrared.
    #[derive(Default, Clone)]
    struct Scanner {
        settings: Rc<RefCell<Vec<(String, String)>>>,
        ir: Rc<Cell<bool>>,
        read: Rc<Cell<usize>>,
        fail_ir: bool,
        rgb_ir: bool,
        reset_source: bool,
    }

    impl ScannerBackend for Scanner {
        fn get_devices(&self, _: bool) -> nv_sane::Result<Vec<DeviceInfo>> {
            Ok(vec![DeviceInfo {
                name: "genesys:libusb:001:009".into(),
                backend: "genesys".into(),
                vendor: "PLUSTEK".into(),
                model: "OpticFilm 8200i".into(),
                kind: "film scanner".into(),
            }])
        }

        fn open(&self, _: &str) -> nv_sane::Result<Box<dyn ScannerHandle>> {
            Ok(Box::new(self.clone()))
        }
    }

    impl ScannerHandle for Scanner {
        fn all_options(&self) -> nv_sane::Result<Vec<OptionDescriptor>> {
            let opt = |name: &str, kind, constraint| OptionDescriptor {
                index: 1,
                name: name.into(),
                title: name.into(),
                desc: String::new(),
                kind,
                unit: OptionUnit::None,
                size: 40,
                cap: 5,
                constraint,
            };
            let mut opts = vec![
                opt("source", OptionKind::String, OptionConstraint::StringList(vec!["Transparency Adapter".into(), "Transparency Adapter Infrared".into()])),
                opt("mode", OptionKind::String, OptionConstraint::StringList(vec!["Gray".into(), "Color".into()])),
                opt("resolution", OptionKind::Int, OptionConstraint::WordList(vec![7200., 3600., 1800., 900.])),
                opt("depth", OptionKind::Int, OptionConstraint::WordList(vec![16.])),
            ];
            for name in ["tl-x", "tl-y", "br-x", "br-y"] {
                opts.push(opt(name, OptionKind::Fixed, OptionConstraint::Range { min: 0.0, max: 25.0, quant: 0.0 }));
            }
            Ok(opts)
        }

        fn get_option(&self, desc: &OptionDescriptor) -> nv_sane::Result<OptionValue> {
            assert_eq!(desc.name, "source");
            let ir = self.ir.get() && !self.reset_source;
            Ok(OptionValue::String(if ir { "Transparency Adapter Infrared" } else { "Transparency Adapter" }.into()))
        }

        fn set_option(&self, desc: &OptionDescriptor, value: &OptionValue) -> nv_sane::Result<SetInfo> {
            if desc.name == "source" {
                self.ir.set(matches!(value, OptionValue::String(s) if s.ends_with("Infrared")));
            }
            self.settings.borrow_mut().push((desc.name.clone(), format!("{value:?}")));
            Ok(SetInfo::default())
        }

        fn start(&self) -> nv_sane::Result<()> {
            self.read.set(0);
            if self.ir.get() && self.fail_ir {
                return Err(nv_sane::SaneError::Status { code: 9, message: "lamp failed".into() });
            }
            Ok(())
        }

        fn get_parameters(&self) -> nv_sane::Result<Parameters> {
            if self.ir.get() && self.rgb_ir {
                return Ok(Parameters { last_frame: true, bytes_per_line: 14, pixels_per_line: 2, lines: Some(2), depth: 16, format: FrameFormat::Rgb });
            }
            let format = if self.ir.get() { FrameFormat::Gray } else { FrameFormat::Rgb };
            Ok(Parameters { last_frame: true, bytes_per_line: format.channels() as usize * 4, pixels_per_line: 2, lines: Some(1), depth: 16, format })
        }

        fn read(&self, buf: &mut [u8]) -> nv_sane::Result<usize> {
            let offset = self.read.get();
            if self.ir.get() && self.rgb_ir {
                // Three-byte reads split 16-bit samples and cross row boundaries.
                let data = [1, 2, 11, 12, 5, 6, 1, 2, 13, 14, 5, 6, 0, 0, 1, 2, 21, 22, 5, 6, 1, 2, 23, 24, 5, 6, 0, 0];
                let n = 3.min(data.len() - offset);
                buf[..n].copy_from_slice(&data[offset..offset + n]);
                self.read.set(offset + n);
                return Ok(n);
            }
            if self.read.replace(1) != 0 {
                return Ok(0);
            }
            let len = self.get_parameters()?.bytes_per_line;
            buf[..len].fill(if self.ir.get() { 1 } else { 2 });
            Ok(len)
        }

        fn cancel(&self) {}
    }

    fn scan(ir: bool, fail_ir: bool) -> (Scanner, Vec<ScanEvent>) {
        scan_with(Scanner { fail_ir, ..Default::default() }, ir, &Quirks::default())
    }

    fn scan_with(scanner: Scanner, ir: bool, quirks: &Quirks) -> (Scanner, Vec<ScanEvent>) {
        let (events, rx) = async_channel::unbounded();
        let (_tx, commands) = async_channel::unbounded();
        do_scan(&scanner, quirks, &events, &Commands::new(commands), "genesys:libusb:001:009", 1800, ir, Some([0.1, 0.2, 0.7, 0.9]), PassPlan::SINGLE);
        (scanner, std::iter::from_fn(|| rx.try_recv().ok()).collect())
    }

    #[test]
    fn cancellation_preserves_queued_commands_and_quit() {
        let (tx, rx) = async_channel::unbounded();
        let commands = Commands::new(rx);
        tx.try_send(WorkerCmd::WatchButtons { device_name: None }).unwrap();
        tx.try_send(WorkerCmd::Cancel).unwrap();
        let (events, rx) = async_channel::unbounded();
        let scanner = Scanner::default();
        do_scan(&scanner, &Quirks::default(), &events, &commands, "test:0", 900, false, None, PassPlan::SINGLE);
        assert!(matches!(rx.try_recv(), Ok(ScanEvent::Cancelled)));
        assert!(scanner.settings.borrow().is_empty());
        assert!(matches!(commands.deferred.borrow_mut().pop_front(), Some(WorkerCmd::WatchButtons { device_name: None })));
        assert!(!commands.cancellation_requested());
        tx.try_send(WorkerCmd::Quit).unwrap();
        assert!(commands.cancellation_requested());
        assert!(matches!(commands.deferred.borrow_mut().pop_front(), Some(WorkerCmd::Quit)));
    }

    #[test]
    fn truncated_plane_is_rejected() {
        let (_tx, rx) = async_channel::unbounded();
        let scanner = Scanner::default();
        scanner.ir.set(true);
        let meta = FrameMeta { format: FrameFormat::Gray, width_px: 2, height_px: Some(2), bytes_per_line: 4, depth: 16, is_last: true };
        let result = read_frame(&scanner, &meta, &Commands::new(rx), &mut |_, _| {}, &mut |_| {});
        assert!(matches!(result, Err(ReadError::Failed(_))));
    }

    #[test]
    fn genesys_rgb_infrared_keeps_one_line_per_row_without_padding() {
        let quirks = Quirks::load(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/devices.toml"));
        let (scanner, events) = scan_with(Scanner { rgb_ir: true, ..Default::default() }, true, &quirks);
        let settings = scanner.settings.borrow();
        assert!(settings[8].1.contains("Infrared") && settings[9].1.contains("Color"));
        assert_eq!(&settings[2..8], &settings[10..]);
        let mut ir = events.iter().skip_while(|e| !matches!(e, ScanEvent::IrFrameStarted { .. }));
        assert!(matches!(ir.next(), Some(ScanEvent::IrFrameStarted { width_px: 2, height_px: Some(2), bytes_per_line: 4, depth: 16 })));
        let mut bytes = vec![];
        for e in ir {
            if let ScanEvent::DataChunk { offset, data } = e {
                assert_eq!(*offset, bytes.len());
                bytes.extend_from_slice(data);
            }
        }
        assert_eq!(bytes, [11, 12, 13, 14, 21, 22, 23, 24]);
        assert!(matches!(&events[events.len() - 2..], [ScanEvent::IrFrameDone, ScanEvent::ScanDone]));
    }

    #[test]
    fn genesys_rejects_a_second_visible_light_scan_and_preserves_colour() {
        let quirks = Quirks::load(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/devices.toml"));
        let (_, events) = scan_with(Scanner { rgb_ir: true, reset_source: true, ..Default::default() }, true, &quirks);
        assert!(events.iter().any(|e| matches!(e, ScanEvent::DataChunk { data, .. } if data.len() == 12)));
        assert!(!events.iter().any(|e| matches!(e, ScanEvent::IrFrameStarted { .. })));
        assert!(matches!(&events[events.len() - 2..], [ScanEvent::InfraredUnavailable(_), ScanEvent::ScanDone]));
    }

    #[test]
    fn original_8200i_reapplies_the_area_depth_and_resolution_after_switching_lamps() {
        let (scanner, events) = scan(true, false);
        let settings = scanner.settings.borrow();
        assert_eq!(settings.len(), 16);
        assert!(settings[0].1.contains("Transparency Adapter") && settings[1].1.contains("Color"));
        assert!(settings[8].1.contains("Infrared") && settings[9].1.contains("Gray"));
        assert_eq!(&settings[2..8], &settings[10..]);
        assert!(matches!(&events[0], ScanEvent::DeviceReady {caps} if caps.resolutions == [900,1800,3600,7200]));
        assert!(events.iter().any(|e| matches!(e, ScanEvent::IrFrameStarted { depth: 16, .. })));
        let chunks: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                ScanEvent::DataChunk { data, .. } => Some(data.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(chunks, [vec![2; 12], vec![1; 4]]);
        assert!(matches!(events.last(), Some(ScanEvent::ScanDone)));
    }

    #[test]
    fn no_extra_pass_for_a_preview_and_no_lost_colour_when_infrared_fails() {
        let (scanner, events) = scan(false, false);
        assert_eq!(scanner.settings.borrow().len(), 8);
        assert!(matches!(events.last(), Some(ScanEvent::ScanDone)));
        let (_, events) = scan(true, true);
        assert!(events.iter().any(|e| matches!(e, ScanEvent::DataChunk{data,..} if data.len() == 12)));
        assert!(matches!(&events[events.len() - 2..], [ScanEvent::InfraredUnavailable(_), ScanEvent::ScanDone]));
    }
}
