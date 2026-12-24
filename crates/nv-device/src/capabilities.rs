use crate::quirks::DeviceQuirks;
use nv_sane::{OptionDescriptor, OptionKind, ScannerHandle};

/// How the device delivers infrared.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum IrStyle {
    /// The `Color+Infrared` mode delivers RGB frame (last_frame=false) then
    /// a GRAY IR frame — our plustek8200i behaviour.
    MultiFrame,
    /// The backend returns a single RGBI frame (unofficial SANE_FRAME_RGBI=0x10).
    Rgbi,
    /// Infrared requires a second acquisition, using either the source or the mode.
    SeparateScan,
    /// No infrared capability.
    None,
}

/// How the film holder advances between frames.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HolderKind {
    /// One frame window; user pushes the holder between frames.
    ManualAdvance,
    /// Multi-frame preview strip (flatbeds with film guide, motorised feeders).
    MultiFrame,
}

/// Everything the app needs to know about a SANE device before scanning.
#[derive(Debug, Clone)]
pub struct DeviceCapabilities {
    /// The SANE device name string.
    pub device_name: String,
    pub vendor: String,
    pub model: String,

    /// Device can scan film at all.
    pub has_film_source: bool,
    /// Name of the `source` option value to use for film (or None if the device
    /// is film-only and has no source option).
    pub film_source_value: Option<String>,

    /// The exact SANE source for a separate, monochrome pass (e.g. Genesys GL845).
    pub ir_source_value: Option<String>,
    pub ir: IrStyle,
    /// True when IR and colour passes share geometry (no alignment needed).
    pub ir_registered: bool,

    /// Available bit depths; 16 preferred.
    pub depths: Vec<u8>,
    /// Available resolutions in DPI (optical steps from word-list, or powers of
    /// two of the maximum for range constraints).
    pub resolutions: Vec<u32>,

    pub scan_area_mm: Option<[f64; 4]>,   // [tl-x, tl-y, br-x, br-y]
    pub film_window_mm: Option<[f64; 2]>, // [width, height]

    pub has_preview_option: bool,
    /// Name of the exposure option (factor), if present.
    pub exposure_option: Option<String>,

    pub holder: HolderKind,
    pub streaming_progress: bool,
    pub recommended_dpi: Option<u32>,

    /// Options the app must neutralise before scanning (set to false / 0 / off).
    pub neutralise: Vec<String>,

    /// SANE sensor options that report a front-panel button press, by option
    /// name. Empty when the device has none, or the backend does not say.
    pub buttons: Vec<String>,
}

impl DeviceCapabilities {
    /// Build from SANE option descriptors and optional quirks.
    pub fn detect(device_name: &str, vendor: &str, model: &str, handle: &dyn ScannerHandle, quirks: Option<&DeviceQuirks>) -> nv_sane::Result<Self> {
        let opts = handle.all_options()?;

        let (film_source, ir_source_value) = film_sources(&opts);
        let has_film_source = film_source.is_some() || quirks.is_some_and(|q| q.film_window_mm.is_some());

        let depths = detect_depths(&opts);
        let mut resolutions = detect_resolutions(&opts);
        if resolutions.is_empty()
            && let Some(steps) = quirks.and_then(|q| q.optical_dpi.as_ref())
        {
            resolutions.clone_from(steps);
        }
        resolutions.retain(|dpi| *dpi > 0);
        resolutions.sort_unstable();
        resolutions.dedup();
        let scan_area_mm = detect_scan_area_mm(&opts);
        let has_preview_option = opts.iter().any(|o| o.name == "preview");
        let buttons = detect_buttons(&opts);
        let exposure_option = detect_exposure_option(&opts);

        // Quirks override / augment what we detect from options.
        let ir = quirks.and_then(|q| q.ir.clone()).unwrap_or_else(|| detect_ir_from_options(&opts));
        let ir_registered = quirks.is_some_and(|q| q.ir_registered);
        let holder = quirks.and_then(|q| q.holder.clone()).unwrap_or_else(|| guess_holder(&scan_area_mm));
        let streaming_progress = quirks.is_some_and(|q| q.streaming_progress);
        let recommended_dpi = quirks.and_then(|q| q.recommended_dpi);
        let neutralise = quirks.map(|q| q.neutralise.keys().cloned().collect()).unwrap_or_default();
        let film_window_mm =
            quirks.and_then(|q| q.film_window_mm).or_else(|| if holder == HolderKind::ManualAdvance { scan_area_mm.map(|[x, y, w, h]| [w - x, h - y]) } else { None });

        Ok(Self {
            device_name: device_name.to_owned(),
            vendor: vendor.to_owned(),
            model: model.to_owned(),
            has_film_source,
            film_source_value: film_source,
            ir_source_value,
            ir,
            ir_registered,
            depths,
            resolutions,
            scan_area_mm,
            film_window_mm,
            has_preview_option,
            exposure_option,
            holder,
            streaming_progress,
            recommended_dpi,
            neutralise,
            buttons,
        })
    }
}

// ── Detection helpers ─────────────────────────────────────────────────────────

/// The original 8200i uses "Transparency Adapter" and "Transparency Adapter
/// Infrared". Source order is driver-specific. Never choose the IR lamp for RGB.
fn film_sources(opts: &[OptionDescriptor]) -> (Option<String>, Option<String>) {
    let source = opts.iter().find(|o| o.name == "source" && o.is_active() && o.is_settable());
    let Some(nv_sane::OptionConstraint::StringList(values)) = source.map(|o| &o.constraint) else {
        return (None, None);
    };
    let is_ir = |s: &str| s.to_ascii_lowercase().contains("infrared");
    let film = values.iter().find(|value| {
        let lower = value.to_ascii_lowercase();
        !is_ir(value) && ["transparen", "film", "slide", "negative", "tpu", "tma"].iter().any(|kw| lower.contains(kw))
    });
    let infrared = film.and_then(|_| values.iter().find(|value| is_ir(value)));
    (film.cloned(), infrared.cloned())
}

fn detect_ir_from_options(opts: &[OptionDescriptor]) -> IrStyle {
    if film_sources(opts).1.is_some() {
        return IrStyle::SeparateScan;
    }
    // Mode option with Color+Infrared / Infrared values
    if let Some(mode_opt) = opts.iter().find(|o| o.name == "mode")
        && let nv_sane::OptionConstraint::StringList(ref values) = mode_opt.constraint
    {
        if values.iter().any(|v| v.contains("Infrared") && v.contains("Color")) {
            return IrStyle::MultiFrame;
        }
        if values.iter().any(|v| v == "Infrared") {
            return IrStyle::SeparateScan;
        }
    }
    // Bool infrared option
    if opts.iter().any(|o| o.name == "infrared" && o.kind == OptionKind::Bool) {
        return IrStyle::MultiFrame;
    }
    IrStyle::None
}

fn detect_depths(opts: &[OptionDescriptor]) -> Vec<u8> {
    let opt = opts.iter().find(|o| o.name == "depth");
    match opt.and_then(|o| match &o.constraint {
        nv_sane::OptionConstraint::WordList(v) => Some(v.clone()),
        _ => None,
    }) {
        Some(list) => list.iter().map(|&d| d as u8).collect(),
        None => vec![8],
    }
}

fn detect_resolutions(opts: &[OptionDescriptor]) -> Vec<u32> {
    let opt = opts.iter().find(|o| o.name == "resolution" || o.name == "x-resolution");
    match opt.map(|o| &o.constraint) {
        Some(nv_sane::OptionConstraint::WordList(v)) => v.iter().map(|&r| r as u32).collect(),
        Some(nv_sane::OptionConstraint::Range { max, .. }) => {
            // Generate power-of-two steps up to max.
            let mut v = Vec::new();
            let mut r = 75u32;
            while r <= *max as u32 {
                v.push(r);
                r *= 2;
            }
            v
        }
        _ => vec![],
    }
}

fn detect_scan_area_mm(opts: &[OptionDescriptor]) -> Option<[f64; 4]> {
    let by_name = |name: &str| opts.iter().find(|o| o.name == name).and_then(|o| if let nv_sane::OptionConstraint::Range { max, .. } = o.constraint { Some(max) } else { None });
    Some([0.0, 0.0, by_name("br-x")?, by_name("br-y")?])
}

fn detect_exposure_option(opts: &[OptionDescriptor]) -> Option<String> {
    opts.iter().find(|o| o.name.starts_with("exposure") || o.name.starts_with("analog-gamma") || o.name.starts_with("gain")).map(|o| o.name.clone())
}

/// Front-panel buttons, as the SANE sensor options that report them.
///
/// A sensor is a boolean the hardware sets and software only reads:
/// `SANE_CAP_HARD_SELECT` together with `SANE_CAP_SOFT_DETECT`. That pair is
/// the whole test, so this finds the buttons on any backend that follows the
/// convention rather than only on the scanners we know about.
///
/// Options that merely report a state rather than an action are left out:
/// a frontend polling for "the user asked for a scan" must not fire because
/// the lid is open or a page is loaded.
fn detect_buttons(opts: &[OptionDescriptor]) -> Vec<String> {
    const NOT_ACTIONS: [&str; 4] = ["page-loaded", "cover-open", "door-open", "power"];

    opts.iter()
        .filter(|o| o.kind == OptionKind::Bool && o.is_hardware_select() && o.is_soft_detect() && o.is_active() && !NOT_ACTIONS.contains(&o.name.as_str()))
        .map(|o| o.name.clone())
        .collect()
}

fn guess_holder(area: &Option<[f64; 4]>) -> HolderKind {
    match area {
        Some([_, _, w, h]) if *w < 40.0 || *h < 30.0 => HolderKind::ManualAdvance,
        _ => HolderKind::MultiFrame,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nv_sane::{OptionConstraint, OptionUnit};

    const SOFT_SELECT: i32 = 1;
    const HARD_SELECT: i32 = 2;
    const SOFT_DETECT: i32 = 4;
    const INACTIVE: i32 = 32;
    const ADVANCED: i32 = 64;

    fn opt(name: &str, kind: OptionKind, cap: i32) -> OptionDescriptor {
        OptionDescriptor {
            index: 1,
            name: name.to_owned(),
            title: name.to_owned(),
            desc: String::new(),
            kind,
            unit: OptionUnit::None,
            size: 4,
            cap,
            constraint: OptionConstraint::None,
        }
    }

    #[test]
    fn original_opticfilm_has_an_independent_infrared_source() {
        let mut source = opt("source", OptionKind::String, SOFT_SELECT | SOFT_DETECT);
        source.constraint = OptionConstraint::StringList(vec!["Transparency Adapter Infrared".into(), "Transparency Adapter".into()]);
        let opts = [source];
        assert_eq!(film_sources(&opts), (Some("Transparency Adapter".into()), Some("Transparency Adapter Infrared".into())));
        assert_eq!(detect_ir_from_options(&opts), IrStyle::SeparateScan);
        let mut without_ir = opts;
        without_ir[0].constraint = OptionConstraint::StringList(vec!["Transparency Adapter".into()]);
        assert_eq!(detect_ir_from_options(&without_ir), IrStyle::None);
    }

    /// A sensor is the hard-select + soft-detect pair, whatever it is called:
    /// that is what lets a scanner we have never seen report its buttons.
    #[test]
    fn finds_sensors_by_capability_not_by_name() {
        let opts = vec![
            opt("scan", OptionKind::Bool, HARD_SELECT | SOFT_DETECT | ADVANCED),
            opt("intelliscan", OptionKind::Bool, HARD_SELECT | SOFT_DETECT | ADVANCED),
            opt("surprise-button", OptionKind::Bool, HARD_SELECT | SOFT_DETECT),
        ];
        assert_eq!(detect_buttons(&opts), ["scan", "intelliscan", "surprise-button"]);
    }

    /// Ordinary settings are not buttons, however boolean they are.
    #[test]
    fn ignores_settable_and_inactive_options() {
        let opts = vec![
            opt("ir-clean", OptionKind::Bool, SOFT_SELECT | SOFT_DETECT),
            opt("preview", OptionKind::Bool, SOFT_SELECT | SOFT_DETECT),
            opt("mode", OptionKind::String, SOFT_SELECT | SOFT_DETECT),
            // A sensor the backend has switched off for this device.
            opt("scan", OptionKind::Bool, HARD_SELECT | SOFT_DETECT | INACTIVE),
            // Hardware-selected but unreadable: nothing to poll.
            opt("write-only", OptionKind::Bool, HARD_SELECT),
        ];
        assert!(detect_buttons(&opts).is_empty());
    }

    /// Sensors that report a state rather than a request must not be treated
    /// as a button: a scan has to be asked for, not inferred from the lid.
    #[test]
    fn ignores_state_sensors() {
        let opts = vec![
            opt("page-loaded", OptionKind::Bool, HARD_SELECT | SOFT_DETECT),
            opt("cover-open", OptionKind::Bool, HARD_SELECT | SOFT_DETECT),
            opt("power", OptionKind::Bool, HARD_SELECT | SOFT_DETECT),
            opt("scan", OptionKind::Bool, HARD_SELECT | SOFT_DETECT),
        ];
        assert_eq!(detect_buttons(&opts), ["scan"]);
    }
}
