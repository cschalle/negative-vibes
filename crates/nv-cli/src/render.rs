use std::fs::File;
use std::io::Write as IoWrite;
use std::path::PathBuf;

use clap::Args;
use nv_film::builtin_profiles;
use nv_process::{
    ProcessParams, estimate_film_base,
    params::{ConversionParams, ImageType, ToneParams},
    process,
};
use nv_store::RawReader;

#[derive(Args)]
pub struct RenderArgs {
    /// Raw PNM input file (from `nv-cli scan`).
    pub input: PathBuf,

    /// Output PPM file path.
    #[arg(long, short)]
    pub output: Option<PathBuf>,

    /// Image type: colour-negative | bw-negative | positive | kodachrome
    #[arg(long, default_value = "colour-negative", value_parser = crate::parse_image_type)]
    pub image_type: ImageType,

    /// Built-in film profile id (e.g. kodak-portra-400, generic-colour-negative).
    #[arg(long, default_value = "generic-colour-negative")]
    pub profile: String,

    /// Override film base as R,G,B in [0,1] (e.g. 0.62,0.31,0.17).
    /// If omitted, auto-estimated from border pixels.
    #[arg(long)]
    pub film_base: Option<String>,

    /// Dust removal: off | correct | mark (`correct` and `mark` need an
    /// RGB+IR scan unless `--dust-method software`).
    #[arg(long, default_value = "correct")]
    pub dust: String,

    /// How to find the defects: infrared (iSRD, needs the IR plane) or
    /// software (SRDx, looks for specks in the picture itself).
    #[arg(long, default_value = "infrared")]
    pub dust_method: String,

    /// Detection sensitivity, 1 to 20; higher finds more.
    #[arg(long, default_value = "12")]
    pub dust_detection: u8,

    /// What software detection looks for: dark | bright | both.
    #[arg(long, default_value = "dark")]
    pub dust_defect: String,

    /// Exposure offset in stops.
    #[arg(long, default_value = "0.0")]
    pub exposure: f32,

    /// How much the dull colours of a faded picture are brought back, 0 to
    /// 100, leaving vivid ones alone. Defaults to what the window starts a
    /// frame of this image type with.
    #[arg(long)]
    pub vibrance: Option<f32>,

    /// Keep the holder: do not cut the opaque mount off the edges of the scan.
    #[arg(long)]
    pub no_auto_crop: bool,

    /// Skip auto levels and render with the tone controls as given. Auto
    /// levels are what the window applies when a frame is opened, so they are
    /// on here too: without them this command's output is not the picture the
    /// application would show.
    #[arg(long)]
    pub no_auto_tone: bool,

    /// Black point [0,1]. Overrides auto levels.
    #[arg(long)]
    pub black_point: Option<f32>,

    /// White point [0,1]. Overrides auto levels.
    #[arg(long)]
    pub white_point: Option<f32>,

    /// Midtone gamma (1.0 = neutral). Overrides auto levels.
    #[arg(long)]
    pub midtone: Option<f32>,

    /// Undo the scanner's measured blur, in percent: 0 off, 100 the measured
    /// default. Needs `--dpi` to say what the scan was, since a raw PNM does
    /// not record it.
    #[arg(long, default_value = "100")]
    pub deconvolve: f32,

    /// What the scan was made at, in dots per inch. Only 3600 has a measured
    /// spread function; anything else leaves `--deconvolve` with nothing to
    /// apply.
    #[arg(long)]
    pub dpi: Option<f32>,

    /// Print per-channel statistics, film base estimate and first bytes.
    #[arg(long)]
    pub diagnose: bool,

    /// Scanner profile for slides: the name of one built with `calibrate`
    /// (from the profile folder) or the path of an `.icc` file. Negatives
    /// ignore it.
    #[arg(long)]
    pub scanner_profile: Option<String>,
}

pub fn run(args: RenderArgs) -> anyhow::Result<()> {
    let buf = RawReader::read(&args.input).map_err(|e| anyhow::anyhow!("Failed to read {}: {e}", args.input.display()))?;

    // The scanner's window is wider than the hole in the holder, so a scan
    // carries a band of the opaque mount on each side. Cut it before anything
    // measures the frame.
    let buf = match (args.no_auto_crop, nv_process::aperture::picture_window(&buf)) {
        (false, Some([x0, y0, x1, y1])) if (x1 - x0 + 1, y1 - y0 + 1) != (buf.width, buf.effective_height()) => {
            println!("Aperture: picture at x {x0}..{x1}, y {y0}..{y1}; cropped from {}×{}", buf.width, buf.effective_height());
            buf.crop(x0, y0, x1 - x0 + 1, y1 - y0 + 1)
        }
        (false, _) => {
            println!("Aperture: no holder or rebate found; nothing cropped");
            buf
        }
        (true, _) => buf,
    };

    let w = buf.width;
    let h = buf.effective_height();
    let bpr = buf.bytes_per_row;
    println!("Input: {}×{} depth={} ch={} bytes_per_row={} ({})", w, h, buf.depth, buf.channels, bpr, args.input.display());

    // Always print first raw bytes so we can spot obvious corruption.
    let raw = buf.as_bytes();
    let preview_len = 24.min(raw.len());
    let first_bytes: Vec<String> = raw[..preview_len].iter().map(|b| format!("{b:02x}")).collect();
    println!("First {} raw bytes: {}", preview_len, first_bytes.join(" "));

    // Per-channel statistics on the raw scan.
    let bps = buf.depth as usize / 8;
    let ch = buf.channels as usize;
    let n_pixels = (w * h) as usize;
    let mut sums = [0f64; 3];
    let mut mins = [f64::MAX; 3];
    let mut maxs = [0f64; 3];
    let scale = if bps == 2 { 65535.0f64 } else { 255.0f64 };

    for y in 0..h as usize {
        for x in 0..w as usize {
            let off = y * bpr + x * ch * bps;
            for c in 0..3.min(ch) {
                let v = nv_image::read_sample(raw, off + c * bps, bps) as f64 / scale;
                sums[c] += v;
                mins[c] = mins[c].min(v);
                maxs[c] = maxs[c].max(v);
            }
        }
    }

    println!("Raw channel stats (linear [0,1]):");
    for c in 0..3.min(ch) {
        let mean = sums[c] / n_pixels as f64;
        println!("  {}: min={:.4} max={:.4} mean={:.4}", ["R", "G", "B"][c], mins[c], maxs[c], mean);
    }

    // Film base estimate from borders.
    let estimated_base = estimate_film_base(&buf);
    println!("Estimated film base: R={:.4} G={:.4} B={:.4}", estimated_base[0], estimated_base[1], estimated_base[2]);

    if args.diagnose {
        // Print more detail about border vs interior pixel stats.
        let border_w = (w as usize / 12).max(4);
        let border_h = (h as usize / 12).max(4);
        let mut border_sums = [0f64; 3];
        let mut border_n = 0usize;
        let mut interior_sums = [0f64; 3];
        let mut interior_n = 0usize;

        for y in 0..h as usize {
            for x in 0..w as usize {
                let off = y * bpr + x * ch * bps;
                let is_border = x < border_w || x >= w as usize - border_w || y < border_h || y >= h as usize - border_h;
                for c in 0..3.min(ch) {
                    let v = nv_image::read_sample(raw, off + c * bps, bps) as f64 / scale;
                    if is_border {
                        border_sums[c] += v;
                        border_n += 1;
                    } else {
                        interior_sums[c] += v;
                        interior_n += 1;
                    }
                }
            }
        }
        let bn = (border_n / 3).max(1) as f64;
        let intn = (interior_n / 3).max(1) as f64;
        println!("Border  mean: R={:.4} G={:.4} B={:.4} ({border_n} samples)", border_sums[0] / bn, border_sums[1] / bn, border_sums[2] / bn);
        println!("Interior mean: R={:.4} G={:.4} B={:.4} ({interior_n} samples)", interior_sums[0] / intn, interior_sums[1] / intn, interior_sums[2] / intn);
    }

    // Build ProcessParams.
    let profiles = builtin_profiles();
    let profile = profiles.iter().find(|p| p.id == args.profile).cloned().unwrap_or_else(|| {
        eprintln!("Profile '{}' not found; using generic-colour-negative", args.profile);
        profiles[0].clone()
    });

    let image_type = args.image_type;

    let input = match &args.scanner_profile {
        None => None,
        Some(v) if v.ends_with(".icc") || v.contains('/') => {
            let path = PathBuf::from(v);
            let name = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
            let bytes = std::fs::read(&path).map_err(|e| anyhow::anyhow!("reading {}: {e}", path.display()))?;
            Some(nv_process::InputProfile::from_icc(&name, &bytes).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?)
        }
        Some(name) => Some(nv_calibrate::load_profile(name)?),
    };
    if let Some(p) = &input {
        println!("Scanner profile: {}", p.name);
    }

    let film_base = if let Some(s) = &args.film_base {
        let parts: Vec<f32> = s.split(',').filter_map(|v| v.trim().parse().ok()).collect();
        if parts.len() == 3 {
            println!("Using manual film base: R={} G={} B={}", parts[0], parts[1], parts[2]);
            Some([parts[0], parts[1], parts[2]])
        } else {
            eprintln!("--film-base must be R,G,B — using auto estimate");
            Some(estimated_base)
        }
    } else {
        println!("Using auto-estimated film base");
        Some(estimated_base)
    };

    let params = ProcessParams {
        image_type,
        profile: profile.clone(),
        conversion: ConversionParams {
            film_base,
            exposure: args.exposure,
            tolerance: 0.0016,
            auto_ccr: true,
            cast_removal: 1.0,
            d_max: None,
            cast_fit: None,
            region: None,
            positive_range: None,
        },
        tone: ToneParams::default(),
        deconv: nv_process::DeconvParams { strength: args.deconvolve, px_per_mm: args.dpi.map(|d| d / 25.4) },
        dust: nv_process::DustParams {
            mode: match args.dust.as_str() {
                "off" => nv_process::DustMode::Off,
                "mark" => nv_process::DustMode::Mark,
                _ => nv_process::DustMode::Correct,
            },
            method: match args.dust_method.as_str() {
                "software" | "srdx" => nv_process::DustMethod::Software,
                _ => nv_process::DustMethod::Infrared,
            },
            defect: match args.dust_defect.as_str() {
                "bright" => nv_process::DefectType::Bright,
                "both" => nv_process::DefectType::Both,
                _ => nv_process::DefectType::Dark,
            },
            detection: args.dust_detection.clamp(1, 20),
            ..Default::default()
        },
        detail: Default::default(),
        // Not Default: the window starts a colour negative with vibrance, and
        // this command exists to show what the window would show.
        colour: nv_process::ColourParams { acr: args.vibrance.unwrap_or_else(|| nv_process::default_vibrance(image_type)), ..Default::default() },
        input,
    };

    // Auto levels first, as the window does, then let any tone option given on
    // the command line override what they chose.
    let mut params = params;
    if params.dust.mode != nv_process::DustMode::Off && params.dust.method == nv_process::DustMethod::Infrared && !image_type.supports_infrared() {
        eprintln!("Infrared is only available for colour negatives. Dust removal is off. Use --dust-method software for this film.");
        params.dust.mode = nv_process::DustMode::Off;
    }
    if !args.no_auto_tone {
        let proxy = nv_process::Proxy::from_raw(&buf, usize::MAX);
        params.tone = nv_process::auto_tone(&proxy, &params);
    }
    if let Some(v) = args.black_point {
        params.tone.black_point = v;
    }
    if let Some(v) = args.white_point {
        params.tone.white_point = v;
    }
    if let Some(v) = args.midtone {
        params.tone.midtone = v;
    }
    let params = params;

    println!(
        "Processing: type={:?} profile='{}' base={:?} exposure={} auto-levels={} (black {:.4}, white {:.4}, midtone {:.3})",
        params.image_type, profile.name, params.conversion.film_base, args.exposure, !args.no_auto_tone, params.tone.black_point, params.tone.white_point, params.tone.midtone
    );
    println!("Dust: mode={:?} method={:?} defect={:?} detection={}", params.dust.mode, params.dust.method, params.dust.defect, params.dust.detection);
    match (args.dpi, params.deconv.is_off()) {
        (_, false) => println!("Deconvolution: {}% of the measured blur", params.deconv.strength),
        (None, true) if args.deconvolve > 0.0 => println!("Deconvolution: off (pass --dpi to say what the scan was)"),
        (Some(d), true) if args.deconvolve > 0.0 => println!("Deconvolution: off ({d} dpi has no measured spread function; 3600 does)"),
        _ => println!("Deconvolution: off"),
    }

    let rgb8 = process(&buf, &params);

    // Output stats.
    let out_sums: [f64; 3] = {
        let mut s = [0f64; 3];
        for i in 0..n_pixels {
            s[0] += rgb8[i * 3] as f64;
            s[1] += rgb8[i * 3 + 1] as f64;
            s[2] += rgb8[i * 3 + 2] as f64;
        }
        s
    };
    println!("Output channel means (0-255):");
    for c in 0..3 {
        println!("  {}: {:.1}", ["R", "G", "B"][c], out_sums[c] / n_pixels as f64);
    }

    // Write output PPM.
    let out_path = args.output.unwrap_or_else(|| {
        let stem = args.input.file_stem().unwrap_or_default().to_string_lossy();
        PathBuf::from(format!("{stem}-rendered.ppm"))
    });

    let mut f = File::create(&out_path)?;
    writeln!(f, "P6\n{w} {h}\n255")?;
    f.write_all(&rgb8)?;
    println!("Saved rendered image to {}", out_path.display());

    // Also write raw-to-rgb8 (sqrt gamma, no pipeline) for comparison.
    let raw_rgb = buf.to_rgb8();
    let raw_out = {
        let stem = out_path.file_stem().unwrap_or_default().to_string_lossy();
        out_path.with_file_name(format!("{stem}-raw.ppm"))
    };
    let mut f2 = File::create(&raw_out)?;
    writeln!(f2, "P6\n{w} {h}\n255")?;
    f2.write_all(&raw_rgb)?;
    println!("Saved raw-gamma preview to {}", raw_out.display());

    Ok(())
}
