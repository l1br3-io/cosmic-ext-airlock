//! The step bench (dev-image-profile, 2026-11-30): what one step of the
//! card costs the daemon, measured headless, in whatever profile this
//! example was built with.
//!
//! One step is the icon pass, the card's rebuild on a cloned snapshot
//! through the system text backend, and its repaint into a fresh buffer:
//! the work `show_selection` plus `Overlay::draw` do for a Tab, a wheel
//! notch or a drag step. Nothing here touches a compositor, so it runs
//! on the host. It asserts nothing: a duration depends on the machine,
//! so the numbers are read and compared across profiles, never gated.
//!
//! Run from the repository root, once per profile:
//!
//! ```text
//! cargo run --example step-bench
//! cargo run --profile dev-image --example step-bench
//! cargo run --release --example step-bench
//! ```
//!
//! The optional argument is the fixture font directory
//! (`res/test-fonts` by default).

use cosmic_ext_airlock::icons;
use cosmic_ext_airlock::switcher::{self, Handle, Scope, Snapshot, State, WorkspaceId};
use cosmic_ext_airlock::text::{FontQuery, TextSystem};
use cosmic_ext_airlock::ui::{
    self, CARD_FLOOR_W, DEFAULT_ROWS, ICON, Palette, StyleProfile, TextBackend, Viewport, Windowing,
};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The list lengths measured, in windows: one that fits the card and
/// two that outgrow it.
const LENGTHS: [usize; 3] = [6, 20, 80];
/// Device pixels per logical pixel, the render scale a 200 % output
/// gives.
const SCALE: u32 = 2;
/// The `w` characters in a title: long enough that most titles elide,
/// as real window titles do under a card's budget.
const TITLE_WS: usize = 90;
/// Steps run before the first measured one, so the text and mask caches
/// are warm as they are on the daemon's second step.
const WARM_STEPS: u32 = 50;
/// The steps one row's numbers are the mean of.
const MEASURED_STEPS: u32 = 250;

/// One step's timings and the card it drew.
struct Measured {
    build: Duration,
    render: Duration,
    width: u32,
    height: u32,
    bar: bool,
    viewport: Viewport,
}

/// A snapshot of `n` windows on one visible workspace, in MRU order.
fn snapshot(n: usize) -> Snapshot {
    let workspace = WorkspaceId(1);
    let long = "w".repeat(TITLE_WS);
    let toplevels = (0..n as u64)
        .map(|i| switcher::Toplevel {
            handle: Handle(i),
            title: format!("Document {i}: {long} - Mozilla Firefox"),
            app_id: "firefox".to_owned(),
            state: State::ACTIVATED,
            workspaces: HashSet::from([workspace]),
            outputs: HashSet::new(),
            last_activated: i,
        })
        .collect();
    Snapshot {
        toplevels,
        workspaces: Vec::new(),
        outputs: Vec::new(),
        visible: vec![workspace],
    }
}

/// One daemon step over `snap` with `selected` highlighted under the
/// window the last step carried (`prev`) and the session's `scrollbar`
/// flag.
fn step(
    snap: &Snapshot,
    selected: Handle,
    icons: &mut icons::Cache,
    system: &mut TextSystem,
    prev: Option<Viewport>,
    scrollbar: bool,
) -> Measured {
    let palette = Palette::dark();
    icons.prepare(
        snap.toplevels
            .iter()
            .map(|toplevel| toplevel.app_id.as_str()),
        ICON,
        SCALE,
        &palette,
    );
    let build_start = Instant::now();
    // The flat session hands its builders an owned snapshot.
    let list = snap.clone();
    let model = ui::overlay_model(
        &list,
        &list.visible,
        selected,
        Scope::CurrentWorkspace,
        icons,
        SCALE,
        &palette,
        StyleProfile::default(),
        Windowing {
            rows: DEFAULT_ROWS,
            width_floor: Some(CARD_FLOOR_W),
            width_ceil: None,
            prev,
            hint_numbers: true,
            scrollbar,
            scroll: None,
        },
        TextBackend::System {
            system,
            query: FontQuery::SansSerif,
        },
    )
    .expect("a snapshot with a visible, activated window always builds a card");
    let built = Instant::now();
    let (cw, ch) = (model.width * SCALE, model.height * SCALE);
    let mut canvas = vec![0u8; (cw * ch * 4) as usize];
    ui::render(
        &model,
        &mut canvas,
        cw,
        ch,
        cw * 4,
        SCALE,
        &palette,
        TextBackend::System {
            system,
            query: FontQuery::SansSerif,
        },
    );
    Measured {
        build: built - build_start,
        render: Instant::now() - built,
        width: model.width,
        height: model.height,
        bar: model.scrollbar.is_some(),
        viewport: model.viewport,
    }
}

fn main() {
    let fonts = std::env::args()
        .nth(1)
        .map_or_else(|| PathBuf::from("res/test-fonts"), PathBuf::from);
    let build = if cfg!(debug_assertions) {
        "debug (opt-level 0)"
    } else {
        "optimized (release or dev-image profile)"
    };
    println!(
        "step bench: {build} build, scale {SCALE}, rows {DEFAULT_ROWS}, fonts {}",
        fonts.display()
    );
    println!(
        "{:>8} {:>10} {:>5} {:>9} {:>11} {:>11} {:>11}",
        "windows", "scrollbar", "bar", "card", "build", "render", "step"
    );
    let mut system = TextSystem::from_dir(Path::new(&fonts));
    // One cache for every row, as the daemon keeps one for its life: the
    // icon pass is a cache hit from the second step on.
    let mut icons = icons::Cache::with_entries(Vec::new(), Box::new(|_name, _size| None));
    for len in LENGTHS {
        let snap = snapshot(len);
        for scrollbar in [false, true] {
            let mut prev = None;
            let (mut build, mut render) = (Duration::ZERO, Duration::ZERO);
            let mut last: Option<(u32, u32, bool)> = None;
            for i in 0..WARM_STEPS + MEASURED_STEPS {
                // Every seventh window: the walk crosses the window's
                // edges the way a long Tab run does.
                let selected = snap.toplevels[(i as usize * 7) % len].handle;
                let measured = step(&snap, selected, &mut icons, &mut system, prev, scrollbar);
                if i >= WARM_STEPS {
                    build += measured.build;
                    render += measured.render;
                }
                prev = Some(measured.viewport);
                last = Some((measured.width, measured.height, measured.bar));
            }
            let (width, height, bar) = last.expect("at least one step runs");
            let (build, render) = (build / MEASURED_STEPS, render / MEASURED_STEPS);
            let step = build + render;
            println!(
                "{len:>8} {scrollbar:>10} {:>5} {width:>4}x{height:<4} {:>8.3} ms {:>8.3} ms {:>8.3} ms",
                if bar { "yes" } else { "no" },
                build.as_secs_f64() * 1e3,
                render.as_secs_f64() * 1e3,
                step.as_secs_f64() * 1e3,
            );
        }
    }
}
