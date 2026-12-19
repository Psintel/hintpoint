use std::io::IsTerminal;
use std::io::Read;
use std::process::ExitCode;
use std::time::Duration;

use clap::Parser;
use hintpoint::cli::Cli;
use hintpoint::config::{self, Config, StartScope};
use hintpoint::exit;
use hintpoint::region::{parse_regions, RegionSpec};
use hintpoint::render::run_benchmark;
use hintpoint::wayland::app::{run_session, SessionOptions};
use hintpoint::wayland::{
    dry_run, fetch_globals, fetch_outputs, watch_outputs, DryRun, WaylandError,
};

fn main() -> ExitCode {
    let cli = Cli::parse();

    if cli.help_config {
        print!("{}", config::help_config());
        return exit_code(exit::OK);
    }
    if cli.list_globals {
        return match fetch_globals() {
            Ok(snapshot) => {
                println!("{:>6}  {:>3}  INTERFACE", "NAME", "VER");
                for global in &snapshot.globals {
                    println!(
                        "{:>6}  v{:>2}  {}",
                        global.name, global.version, global.interface
                    );
                }
                exit_code(exit::OK)
            }
            Err(e) => fail_wayland(e),
        };
    }
    if cli.list_outputs {
        return match fetch_outputs() {
            Ok(layout) => {
                println!("Outputs ({}):", layout.outputs().len());
                for output in layout.outputs() {
                    let (buffer_width, buffer_height) = output.buffer_size();
                    let r = output.logical_rect;
                    println!(
                        "  {:<12} logical {}x{}+{}+{}  physical {}x{}  scale {}  buffer {}x{}  transform {}",
                        output.name,
                        number(r.width),
                        number(r.height),
                        r.x,
                        r.y,
                        output.physical_size.0,
                        output.physical_size.1,
                        output.integer_scale,
                        buffer_width,
                        buffer_height,
                        output.transform_raw,
                    );
                }
                match layout.bounding_box() {
                    Some(bbox) => println!(
                        "Layout bounding box (global logical): {}x{}+{}+{}",
                        number(bbox.width),
                        number(bbox.height),
                        number(bbox.x),
                        number(bbox.y)
                    ),
                    None => println!("Layout bounding box: none"),
                }
                exit_code(exit::OK)
            }
            Err(e) => fail_wayland(e),
        };
    }
    if let Some(seconds) = cli.watch_outputs {
        return match watch_outputs(Duration::from_secs(seconds)) {
            Ok(report) => {
                println!(
                    "Initial layout ({} outputs): {}",
                    report.initial.outputs().len(),
                    describe(&report.initial)
                );
                println!("Observed {} layout update(s):", report.updates.len());
                for (i, update) in report.updates.iter().enumerate() {
                    println!("  update #{}: {}", i + 1, describe(update));
                }
                exit_code(exit::OK)
            }
            Err(e) => fail_wayland(e),
        };
    }
    if cli.bench_render {
        return match run_benchmark(12) {
            Ok(rows) => {
                println!(
                    "{:<18} {:>11} {:>9} {:>9} {:>9} {:>9}",
                    "SCENARIO", "BUFFER", "COLD(ms)", "AVG(ms)", "P95(ms)", "SWIZ(ms)"
                );
                for row in rows {
                    println!(
                        "{:<18} {:>11} {:>9.2} {:>9.2} {:>9.2} {:>9.2}",
                        row.scenario,
                        format!("{}x{}", row.width, row.height),
                        row.cold_first_ms,
                        row.warm_avg_ms,
                        row.warm_p95_ms,
                        row.swizzle_avg_ms,
                    );
                }
                exit_code(exit::OK)
            }
            Err(e) => fail(e, exit::WAYLAND),
        };
    }

    // Configuration: defaults, then the file, then -o, then --scope and --warp-strategy.
    let overrides = match cli.overrides() {
        Ok(overrides) => overrides,
        Err(message) => return fail(message, exit::CONFIG),
    };
    let cfg = match Config::load(cli.config.as_deref(), &overrides) {
        Ok(cfg) => cfg,
        Err(e) => return fail(e, exit::CONFIG),
    };
    // Validated by `Config::validate`; a failure here cannot happen through the CLI.
    let scope = match cfg.scope() {
        Ok(scope) => scope,
        Err(message) => return fail(message, exit::CONFIG),
    };

    if cli.detect_regions {
        return match detect_and_print(cli.detect_buttons) {
            Ok(()) => exit_code(exit::OK),
            Err(e) => fail(e, exit::WAYLAND),
        };
    }

    if cli.dry_run {
        return match dry_run(cli.print_only) {
            Ok(report) => exit_code(print_dry_run(&report, &cfg, &scope)),
            Err(e) => fail_wayland(e),
        };
    }

    if cli.drag && cli.print_only {
        return fail(
            "--drag cannot be combined with --print-only: nothing would be pressed",
            exit::CONFIG,
        );
    }
    // Floating regions: piped stdin wins over the configuration's [[regions]].
    let region_specs = if cfg
        .general
        .modes
        .0
        .iter()
        .any(|mode| matches!(mode, config::Mode::Floating))
        && !std::io::stdin().is_terminal()
    {
        let mut text = String::new();
        if std::io::stdin().read_to_string(&mut text).is_err() {
            return fail("cannot read the regions from stdin", exit::CONFIG);
        }
        match parse_regions(&text) {
            Ok(specs) => specs,
            Err(e) => return fail(e, exit::CONFIG),
        }
    } else {
        cfg.regions
            .iter()
            .map(|entry| RegionSpec::parse(&entry.rect))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| fail(e, exit::CONFIG))
            .unwrap_or_default()
    };
    let debug = cfg.general.debug || cli.verbose;
    let options = SessionOptions {
        cfg,
        scope,
        print_only: cli.print_only,
        click: cli.click,
        drag: cli.drag,
        region_specs,
        detect: cli.detect,
        detect_buttons: cli.detect_buttons,
    };
    match run_session(options, debug) {
        Ok(code) => exit_code(code),
        Err(e) => fail_wayland(e),
    }
}

fn exit_code(value: i32) -> ExitCode {
    ExitCode::from(value as u8)
}

/// Print an error the way every failing path does and return the exit code to end with.
fn fail(message: impl std::fmt::Display, code: i32) -> ExitCode {
    eprintln!("hintpoint: {message}");
    exit_code(code)
}

fn fail_wayland(error: WaylandError) -> ExitCode {
    let code = wayland_code(&error);
    fail(error, code)
}

fn wayland_code(error: &WaylandError) -> i32 {
    match error {
        WaylandError::MissingGlobal(_) => exit::NO_PROTOCOLS,
        _ => exit::WAYLAND,
    }
}

/// `--detect-regions`: print the detected regions as WxH+X+Y lines. The compositor's window
/// list first (where available), the pixel heuristic per output as the fallback.
fn detect_and_print(buttons: bool) -> Result<(), WaylandError> {
    let view = hintpoint::wayland::open_output_view()?;
    if !buttons {
        // The window list cannot know buttons; the pixel scans below handle those.
        if let Ok(windows) = hintpoint::ipc::hyprland_client_windows() {
            if !windows.is_empty() {
                for window in windows {
                    let r = window.rect;
                    println!(
                        "{}x{}+{}+{} {}",
                        crate_number(r.width),
                        crate_number(r.height),
                        crate_number(r.x),
                        crate_number(r.y),
                        window.class
                    );
                }
                return Ok(());
            }
        }
    }
    let scope = hintpoint::region::SelectionSpace::all(&view.layout);
    for output in scope.outputs {
        let Some(proxy) = view.proxies.get(&output.id) else {
            continue;
        };
        let frame =
            hintpoint::capture::capture_output(&view.conn, proxy, Duration::from_millis(1000))
                .map_err(WaylandError::Other)?;
        if buttons {
            for rect in hintpoint::detect::detect_buttons(
                &frame.pixels,
                frame.width,
                frame.height,
                frame.stride,
                frame.rgb_first,
                &output,
            ) {
                println!(
                    "{}x{}+{}+{}",
                    crate_number(rect.width),
                    crate_number(rect.height),
                    crate_number(rect.x),
                    crate_number(rect.y)
                );
            }
            continue;
        }
        let cell = (frame.width / 480).max(4);
        for rect in hintpoint::detect::detect_regions(
            &frame.pixels,
            frame.width,
            frame.height,
            frame.stride,
            &output,
            cell,
        ) {
            println!(
                "{}x{}+{}+{} {}",
                crate_number(rect.width),
                crate_number(rect.height),
                crate_number(rect.x),
                crate_number(rect.y),
                output.name
            );
        }
    }
    Ok(())
}

fn crate_number(value: f64) -> String {
    let rounded = value.round();
    if (value - rounded).abs() < 1e-3 {
        format!("{}", rounded as i64)
    } else {
        format!("{value:.2}")
    }
}

/// `1920x1080+1920+0, eDP-1 1920x1080+3840+0`
fn describe(layout: &hintpoint::layout::OutputLayout) -> String {
    layout
        .outputs()
        .iter()
        .map(|output| {
            let r = output.logical_rect;
            format!(
                "{} {}x{}+{}+{}",
                output.name,
                number(r.width),
                number(r.height),
                number(r.x),
                number(r.y)
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Integers without a fraction.
fn number(value: f64) -> String {
    let rounded = value.round();
    if (value - rounded).abs() < 1e-3 {
        format!("{}", rounded as i64)
    } else {
        format!("{value:.2}")
    }
}

/// Report whether a session could start now. Returns the exit code for the report.
fn print_dry_run(report: &DryRun, cfg: &Config, scope: &StartScope) -> i32 {
    let mut code = exit::OK;

    if report.missing.is_empty() {
        println!("protocols: every protocol a session needs is available");
    } else {
        println!("protocols: MISSING {}", report.missing.join(", "));
        code = exit::NO_PROTOCOLS;
    }
    println!(
        "fractional scale: {}",
        if report.fractional_scale {
            "supported"
        } else {
            "not supported, fractional scales render blurred"
        }
    );
    println!(
        "virtual pointer: {}",
        if report.per_output_pointer {
            "v2, a pointer can be bound to one output"
        } else {
            "v1, the layout-wide pointer only"
        }
    );

    println!("outputs ({}):", report.layout.outputs().len());
    for output in report.layout.outputs() {
        let r = output.logical_rect;
        println!(
            "  {:<12} {}x{}+{}+{}  scale {}",
            output.name,
            number(r.width),
            number(r.height),
            number(r.x),
            number(r.y),
            output.integer_scale
        );
    }
    if report.layout.outputs().is_empty() {
        println!("outputs: the compositor advertises none");
        code = exit::CONFIG;
    }

    let names: Vec<&str> = report
        .layout
        .outputs()
        .iter()
        .map(|output| output.name.as_str())
        .collect();
    match scope {
        StartScope::All => println!("scope: all ({})", names.join(", ")),
        StartScope::Cursor => {
            println!("scope: cursor, the output under the pointer when the session starts")
        }
        StartScope::Output(name) => {
            if names.contains(&name.as_str()) {
                println!("scope: {name}");
            } else {
                println!(
                    "scope: output '{name}' not found (available: {})",
                    names.join(", ")
                );
                code = exit::CONFIG;
            }
        }
    }
    println!("warp strategy: {}", cfg.general.warp_strategy);
    println!(
        "modes: {}",
        cfg.general
            .modes
            .0
            .iter()
            .map(|mode| mode.name())
            .collect::<Vec<_>>()
            .join(",")
    );
    println!(
        "dry run: {}",
        if code == exit::OK {
            "a session can start"
        } else {
            "a session cannot start"
        }
    );
    code
}
