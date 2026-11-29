//! COSMIC appearance stores, read: the shared "follow the desktop"
//! seam.
//!
//! COSMIC Settings persists its appearance values as one RON file per
//! key under a user and a system store root; this module hand-reads
//! the ones the switcher follows. Deliberately a hand read:
//! `cosmic-config` is a git-only tree pulling `notify` +
//! `atomicwrites` (a second git repo) + serde/ron/tracing, far too
//! much for a handful of booleans and colors (the TH3 decision,
//! ratified 2026-11-04). Reads happen once per session open, on the
//! gesture path, so this is a few small file reads at most and never
//! fatal: any miss is `None`, and the caller paints its documented
//! default (`Palette::resolve` dark, the accent's caller the neutral
//! lift).
//!
//! Four answers live here: the ThemeMode dark/light bool (one
//! bare RON bool per key, v1), the per-polarity theme accent (v2 hex
//! strings with a v1 f32 fallback), the corner style (a `CornerRadii`
//! classifier), and the interface density (a bare enum word); the
//! last two through the same version ladder `cosmic-config` itself
//! chains. The ladder is the shared seam: every future follow reads
//! through it too.

use std::path::{Path, PathBuf};

/// The system-default ThemeMode `is_dark`, cosmic-config's fallback when
/// no user value exists (`/usr/share/cosmic`, xdg prefix `cosmic`).
const SYSTEM_IS_DARK_PATH: &str = "/usr/share/cosmic/com.system76.CosmicTheme.Mode/v1/is_dark";

/// Whether the COSMIC desktop prefers a dark theme: the user's
/// `ThemeMode` `is_dark` when it exists and parses, else the system
/// default, else `None` (with one diagnostic: the caller paints dark).
pub fn system_prefers_dark() -> Option<bool> {
    let preference = preference_at(
        user_is_dark_path().as_deref(),
        Path::new(SYSTEM_IS_DARK_PATH),
    );
    if preference.is_none() {
        eprintln!("airlock daemon: no readable COSMIC theme preference; auto paints dark");
    }
    preference
}

/// The user's `ThemeMode` `is_dark` under COSMIC's config rule: the
/// user store root plus this key's path. `None` when the environment
/// names neither root; the system default still serves.
fn user_is_dark_path() -> Option<PathBuf> {
    user_cosmic_root().map(|root| {
        root.join("com.system76.CosmicTheme.Mode")
            .join("v1")
            .join("is_dark")
    })
}

/// The user's COSMIC store root: `$XDG_CONFIG_HOME` (absolute) else
/// `$HOME/.config`, plus `cosmic`, cosmic-config's `Config::new_inner`
/// rule, the same one the installer and `settings` use. `None` when
/// the environment names neither. Crate-visible so `workspace_mode`
/// reads the same root (display-scope, 2026-11-29).
pub(crate) fn user_cosmic_root() -> Option<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".config")));
    config.map(|dir| dir.join("cosmic"))
}

/// The preference from `user` when it exists and parses, else `system`,
/// else `None`.
fn preference_at(user: Option<&Path>, system: &Path) -> Option<bool> {
    user.and_then(read_preference)
        .or_else(|| read_preference(system))
}

/// The parseable preference in one file, `None` for any miss (absent,
/// unreadable, garbage): COSMIC's store is one bare RON bool per file,
/// and the fallback ladder lives in [`preference_at`].
fn read_preference(path: &Path) -> Option<bool> {
    parse_preference(&std::fs::read(path).ok()?)
}

/// A bare RON bool: `true` or `false`, whitespace-padded as files are.
/// Anything else (garbage, empty, non-UTF-8) is `None`, never a panic.
fn parse_preference(bytes: &[u8]) -> Option<bool> {
    match std::str::from_utf8(bytes).ok()?.trim() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

// --- The accent follow -----------------------------------------------------
//
// The selection band's follow target: the COSMIC accent's `base` color,
// per polarity, read through the same version ladder cosmic-config
// chains. Everything here is a read: Airlock observes the stores
// cosmic-settings owns; it never writes them and never creates the
// directories cosmic-config's `Config::new` does as a side effect.

/// The system-wide COSMIC store root (xdg data prefix `cosmic`),
/// crate-visible to `workspace_mode` (display-scope, 2026-11-29).
pub(crate) const SYSTEM_COSMIC_ROOT: &str = "/usr/share/cosmic";

/// The per-polarity theme store ids (`cosmic-theme`'s `DARK_THEME_ID` /
/// `LIGHT_THEME_ID`): accents are real per-polarity values, not one
/// color the theme recolors.
const THEME_DARK_ID: &str = "com.system76.CosmicTheme.Dark";
const THEME_LIGHT_ID: &str = "com.system76.CosmicTheme.Light";

/// The accent key and its store version: `Theme` is a v2 store, with
/// the v1 fallback below it, where this machine's live accent
/// actually sits (the store record's §2 rule).
const ACCENT_KEY: &str = "accent";
const ACCENT_VERSION: u32 = 2;

/// The COSMIC accent's `base` color for one polarity (`true` = dark),
/// as straight `0xRRGGBB`: the selection band's follow target, the
/// desktop's personality in the one place a glance tracks it. Read
/// through the full version ladder over the per-polarity store, both
/// serializations decoded, alpha discarded (followed colors are forced
/// opaque). `None` on any miss (never a broken switch) with one
/// aggregated diagnostic naming every rung that missed; the caller
/// falls back to the neutral lift.
pub fn accent_base(dark: bool) -> Option<u32> {
    let (value, missed) = accent_base_at(
        user_cosmic_root().as_deref(),
        Path::new(SYSTEM_COSMIC_ROOT),
        dark,
    );
    if value.is_none() {
        eprintln!(
            "airlock daemon: no readable COSMIC accent ({}); the selection band uses the neutral lift",
            missed.join(", ")
        );
    }
    value
}

/// The accent answer over explicit store roots: the testable core of
/// [`accent_base`]: `(value, missed)`. `missed` is empty on a hit; on a
/// total miss it labels every rung tried, `"{origin} {id}/v{v}/{key}"`,
/// for the caller's one aggregated diagnostic line.
fn accent_base_at(
    user_root: Option<&Path>,
    system_root: &Path,
    dark: bool,
) -> (Option<u32>, Vec<String>) {
    ladder_at(
        user_root,
        system_root,
        if dark { THEME_DARK_ID } else { THEME_LIGHT_ID },
        ACCENT_VERSION,
        ACCENT_KEY,
        parse_accent_base,
    )
}

/// Reads one key through the version ladder cosmic-config itself chains
/// (store record §2): user v`version` → user v`version − 1` → system
/// v`version`: a v2 config never consults system v1, and the middle
/// rung is load-bearing (a v1-era user tweak must outrank the system
/// default). Each rung is one read-only `read_to_string`; nothing is
/// ever created. A rung whose text does not parse is a miss and the
/// ladder continues; the answer is the first value, or `None` with
/// every rung labeled, never a panic. Crate-visible: `workspace_mode`
/// reads the mode through the same ladder (display-scope, 2026-11-29).
pub(crate) fn ladder_at<T>(
    user_root: Option<&Path>,
    system_root: &Path,
    id: &str,
    version: u32,
    key: &str,
    parse: impl Fn(&str) -> Option<T>,
) -> (Option<T>, Vec<String>) {
    let rung = |root: &Path, v: u32| root.join(id).join(format!("v{v}")).join(key);
    let label = |origin: &str, v: u32| format!("{origin} {id}/v{v}/{key}");
    let mut rungs: Vec<(String, PathBuf)> = Vec::new();
    if let Some(root) = user_root {
        rungs.push((label("user", version), rung(root, version)));
        if version > 1 {
            rungs.push((label("user", version - 1), rung(root, version - 1)));
        }
    }
    rungs.push((label("system", version), rung(system_root, version)));
    let mut missed = Vec::new();
    for (name, path) in rungs {
        if let Some(value) = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| parse(&text))
        {
            return (Some(value), Vec::new());
        }
        missed.push(name);
    }
    (None, missed)
}

/// The accent `base` from one `Component` file's text: the one field
/// the accent follow reads, through the shared color decode.
fn parse_accent_base(text: &str) -> Option<u32> {
    parse_color(text, "base")
}

/// The `field` color from one store file's text, whichever
/// serialization it carries: v2 quotes a `#RRGGBBAA` hex string, v1
/// writes a named f32 tuple. Alpha is parsed then discarded in both:
/// followed colors are forced opaque, the store's translucency never
/// reaches the card. Any miss (no such field, wrong shape, non-hex,
/// non-finite) is `None`, never a panic.
fn parse_color(text: &str, field: &str) -> Option<u32> {
    hex_color(text, field).or_else(|| f32_color(text, field))
}

/// The `field`'s value text: what follows its colon on the line that
/// names it no deeper than the file's own struct, surrounding space
/// and a trailing comma removed. The struct's fields sit at depth 1 (a
/// bare field line, depth 0, is the store record's way of quoting one
/// field, and it answers too); a block nested in the struct (a
/// `Container`'s `component`, which carries its own `base` and `on`)
/// sits deeper and never answers. A tuple that opens on the naming
/// line runs through the line that closes it, because the v1 printer
/// writes one channel per line. `None` when no such line names the
/// field or when its tuple never closes.
fn top_level_field<'a>(text: &'a str, field: &str) -> Option<&'a str> {
    let prefix = format!("{field}:");
    let mut depth = 0usize;
    let mut offset = 0usize;
    let mut start = None;
    for piece in text.split_inclusive('\n') {
        let (opens, closes) = parens(piece);
        if depth <= 1 && start.is_none() {
            start = piece
                .trim_start()
                .strip_prefix(prefix.as_str())
                .map(|rest| offset.saturating_add(piece.len() - rest.len()));
        }
        offset = offset.saturating_add(piece.len());
        depth = depth.saturating_add(opens).saturating_sub(closes);
        if let Some(from) = start
            && depth <= 1
        {
            return Some(text.get(from..offset)?.trim().trim_end_matches(','));
        }
    }
    None
}

/// The `(` and `)` counts of one line outside its double quotes, so a
/// quoted value can never move the depth.
fn parens(line: &str) -> (usize, usize) {
    let mut quoted = false;
    line.chars().fold((0, 0), |(opens, closes), c| match c {
        '"' => {
            quoted = !quoted;
            (opens, closes)
        }
        '(' if !quoted => (opens.saturating_add(1), closes),
        ')' if !quoted => (opens, closes.saturating_add(1)),
        _ => (opens, closes),
    })
}

/// The `field`'s quoted `#RRGGBBAA` (or `#RRGGBB`) value to straight
/// `0xRRGGBB`: the alpha byte parsed then dropped.
fn hex_color(text: &str, field: &str) -> Option<u32> {
    let hex = top_level_field(text, field)?
        .strip_prefix('"')?
        .strip_suffix('"')?;
    let digits = hex.strip_prefix('#').unwrap_or(hex);
    match digits.len() {
        6 => u32::from_str_radix(digits, 16).ok(),
        8 => u32::from_str_radix(digits, 16).ok().map(|argb| argb >> 8),
        _ => None,
    }
}

/// The `field`'s v1 tuple `(red: …, green: …, blue: …, alpha: …)` to
/// straight `0xRRGGBB`: each channel through [`channel`]; `alpha`
/// ignored.
fn f32_color(text: &str, field: &str) -> Option<u32> {
    let group = top_level_field(text, field)?.strip_prefix('(')?;
    Some(
        (u32::from(channel(group, "red")?)) << 16
            | (u32::from(channel(group, "green")?)) << 8
            | u32::from(channel(group, "blue")?),
    )
}

/// One named channel of a v1 color tuple: f32-to-u8, clamped to `0..=1`,
/// rounded to the nearest of 255, non-finite rejected.
fn channel(group: &str, name: &str) -> Option<u8> {
    let rest = group.split_once(&format!("{name}:"))?.1;
    let end = rest.find([',', ')']).unwrap_or(rest.len());
    let value = rest[..end].trim().parse::<f32>().ok()?;
    if !value.is_finite() {
        return None;
    }
    Some((value.clamp(0.0, 1.0) * 255.0).round() as u8)
}

// --- The container colors follow ------------------------------------------
//
// The default card's two colors' follow target: the `base` (the fill)
// and `on` (the text) of the polarity's `background` container, read
// through the accent's ladder and the shared color decode. A
// `Container` nests a `component` block with its own `base` and `on`
// (the widgets' colors, one depth deeper); the read takes the
// container's top-level pair only. As everywhere here: read-only,
// never fatal, a miss carries one aggregated diagnostic and the caller
// paints Airlock's own card.

/// The background container key, in the per-polarity theme store the
/// accent also reads.
const CONTAINER_KEY: &str = "background";

/// The COSMIC theme's two window colors for one polarity (`true` =
/// dark): `background.base` (the fill) and `background.on` (the text)
/// as straight `0xRRGGBB`, the default card's follow target. Read
/// through the full version ladder over the per-polarity store, both
/// serializations decoded, alpha discarded (the solid card owns its
/// alpha byte). `None` on any miss (never a broken switch) with one
/// aggregated diagnostic naming every rung that missed; the caller
/// falls back to Airlock's own card.
pub fn container_base(dark: bool) -> Option<(u32, u32)> {
    let (value, missed) = container_base_at(
        user_cosmic_root().as_deref(),
        Path::new(SYSTEM_COSMIC_ROOT),
        dark,
    );
    if value.is_none() {
        eprintln!(
            "airlock daemon: no readable COSMIC theme colors ({}); the card keeps Airlock's own colors",
            missed.join(", ")
        );
    }
    value
}

/// The container answer over explicit store roots: the testable core
/// of [`container_base`], the accent ladder's shape.
fn container_base_at(
    user_root: Option<&Path>,
    system_root: &Path,
    dark: bool,
) -> (Option<(u32, u32)>, Vec<String>) {
    ladder_at(
        user_root,
        system_root,
        if dark { THEME_DARK_ID } else { THEME_LIGHT_ID },
        ACCENT_VERSION,
        CONTAINER_KEY,
        parse_container,
    )
}

/// The container's top-level `base` and `on` from one `Container`
/// file's text, each whichever serialization it carries. Both must
/// decode: a file with one of the two is a miss, never a half answer.
fn parse_container(text: &str) -> Option<(u32, u32)> {
    Some((parse_color(text, "base")?, parse_color(text, "on")?))
}

// --- The frosted follows ----------------------------------------------------
//
// The glass card's two follow targets (cosmic-glass, 2026-11-29): the
// desktop's "Frosted system interface" toggle, the family flag COSMIC's
// own launcher and app library gate their blur on (record §11.4), and
// the see-through level the desktop couples to its blur strength:
// `transparent_background` is the `background` container at frosted
// alpha, a cache cosmic-settings writes on every theme change from
// `alpha_map[frosted]` (record §4). Both live in the per-polarity theme
// store every other theme read uses and ride the same ladder. As
// everywhere here: read-only, never fatal, a miss carries one
// aggregated diagnostic and the caller keeps the solid card.

/// The two keys, in the per-polarity theme store the accent also reads.
const FROSTED_SYSTEM_INTERFACE_KEY: &str = "frosted_system_interface";
const TRANSPARENT_BACKGROUND_KEY: &str = "transparent_background";

/// The validity floor on a followed frosted alpha (cosmic-glass,
/// 2026-11-29): the level itself is the desktop's, but a store
/// answering below this byte is treated as corrupt or unknown and never
/// painted, because a card that see-through reads as missing rather
/// than frosted.
const FROSTED_ALPHA_FLOOR: u8 = 0x80;

/// The frosted alpha when no store rung answers: `Medium` at 0.76154,
/// cosmic-theme's default `frosted` strength through its default
/// `alpha_map` (record §11.3), the byte the system store carries.
// The daemon's resolution consumes it (cosmic-glass G3); the read lands
// and pins before its caller, the unconsumed-API precedent
// (`container_base`, `dragged_window`): an `allow`, not an `expect`,
// until the first caller arrives.
#[allow(dead_code)]
pub const FROSTED_ALPHA_DEFAULT: u8 = 0xC2;

/// Whether the desktop frosts its system interface for one polarity
/// (`true` = dark): the "Frosted system interface" toggle, the family
/// flag COSMIC's launcher and app library follow (record §11.4), read
/// through the full version ladder over the per-polarity store as a
/// bare RON bool. `None` on any miss (never a broken switch) with one
/// aggregated diagnostic naming every rung that missed; the caller
/// keeps the solid card.
// Unconsumed until the daemon's resolution (cosmic-glass G3), the
// precedent above.
#[allow(dead_code)]
pub fn frosted_system_interface(dark: bool) -> Option<bool> {
    let (value, missed) = frosted_system_interface_at(
        user_cosmic_root().as_deref(),
        Path::new(SYSTEM_COSMIC_ROOT),
        dark,
    );
    if value.is_none() {
        eprintln!(
            "airlock daemon: no readable COSMIC frosted system interface ({}); the card stays solid",
            missed.join(", ")
        );
    }
    value
}

/// The frosted-flag answer over explicit store roots: the testable core
/// of [`frosted_system_interface`], the accent ladder's shape.
fn frosted_system_interface_at(
    user_root: Option<&Path>,
    system_root: &Path,
    dark: bool,
) -> (Option<bool>, Vec<String>) {
    ladder_at(
        user_root,
        system_root,
        if dark { THEME_DARK_ID } else { THEME_LIGHT_ID },
        ACCENT_VERSION,
        FROSTED_SYSTEM_INTERFACE_KEY,
        |text| parse_preference(text.as_bytes()),
    )
}

/// The desktop's own see-through level for a frosted card of one
/// polarity (`true` = dark): the alpha byte of the `transparent_background`
/// container's top-level `base`, the cache of `alpha_map[frosted]`
/// (record §4), read through the same ladder with both serializations
/// decoded. `None` on any miss and on a value below [`FROSTED_ALPHA_FLOOR`]
/// (never an invisible card), with one aggregated diagnostic; the
/// caller then uses [`FROSTED_ALPHA_DEFAULT`].
// Unconsumed until the daemon's resolution (cosmic-glass G3), the
// precedent above.
#[allow(dead_code)]
pub fn frosted_alpha(dark: bool) -> Option<u8> {
    let (value, missed) = frosted_alpha_at(
        user_cosmic_root().as_deref(),
        Path::new(SYSTEM_COSMIC_ROOT),
        dark,
    );
    if value.is_none() {
        eprintln!(
            "airlock daemon: no usable COSMIC frosted alpha ({}); the frosted card uses the desktop's default, 0x{FROSTED_ALPHA_DEFAULT:02X}",
            missed.join(", ")
        );
    }
    value
}

/// The frosted-alpha answer over explicit store roots: the testable core
/// of [`frosted_alpha`]. `None` when every rung missed, or when the rung
/// that answered carries an alpha below [`FROSTED_ALPHA_FLOOR`]: the
/// ladder stops there, because the store spoke and its answer is
/// unusable, and `missed` then holds that one word in place of the
/// rungs.
fn frosted_alpha_at(
    user_root: Option<&Path>,
    system_root: &Path,
    dark: bool,
) -> (Option<u8>, Vec<String>) {
    let (value, mut missed) = ladder_at(
        user_root,
        system_root,
        if dark { THEME_DARK_ID } else { THEME_LIGHT_ID },
        ACCENT_VERSION,
        TRANSPARENT_BACKGROUND_KEY,
        parse_frosted_alpha,
    );
    if let Some(alpha) = value
        && alpha < FROSTED_ALPHA_FLOOR
    {
        missed.push(format!(
            "an answered alpha {alpha:#04X} is below the {FROSTED_ALPHA_FLOOR:#04X} floor"
        ));
        return (None, missed);
    }
    (value, missed)
}

/// The top-level `base`'s alpha byte from one `Container` file's text,
/// whichever serialization it carries: the v2 `#RRGGBBAA` hex's last
/// pair, or the v1 tuple's `alpha` through the channel rule. The
/// container's own `base` answers, never the nested `component`'s. Any
/// miss (no such field, wrong shape, non-hex, non-finite) is `None`,
/// never a panic.
fn parse_frosted_alpha(text: &str) -> Option<u8> {
    let base = top_level_field(text, "base")?;
    hex_alpha(base).or_else(|| f32_alpha(base))
}

/// A quoted `#RRGGBBAA`'s alpha byte, its last pair.
fn hex_alpha(value: &str) -> Option<u8> {
    let hex = value.strip_prefix('"')?.strip_suffix('"')?;
    let digits = hex.strip_prefix('#').unwrap_or(hex);
    if digits.len() != 8 || !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    u8::from_str_radix(digits.get(6..8)?, 16).ok()
}

/// A v1 `(red: …, green: …, blue: …, alpha: …)` tuple's `alpha`.
fn f32_alpha(value: &str) -> Option<u8> {
    channel(value.strip_prefix('(')?, "alpha")
}

// --- The style and density follows ----------------------------------------
//
// The card's geometry follows the desktop: COSMIC Appearance's style
// choice (round / slightly-round / square) and interface density
// (compact / comfortable / spacious), each one more read through the
// shared ladder. Style is polarity-independent: cosmic-settings
// writes both theme stores on every style change (record §1), so the
// read takes one side, Dark, the record's quoted path; the accent's
// polarity question does not arise. As everywhere here: read-only,
// never fatal, misses carry one aggregated diagnostic and the caller
// paints its documented default.

/// The desktop's corner style, classified from COSMIC Appearance's
/// style choice (`v2/corner_radii`). The ladder values it feeds live
/// in `ui`; this type is the store's vocabulary, not the card's.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Style {
    /// COSMIC's factory default (`radius_m ≈ 16`), and the miss
    /// default: an unreadable store keeps the card Airlock has always
    /// painted.
    #[default]
    Round,
    /// `radius_m ≈ 8`.
    SlightlyRound,
    /// The all-2s preset: this machine's desktop.
    Square,
}

/// The desktop's interface density from `CosmicTk/v1/interface_density`
/// (record §3.3). The store's middle word is `Standard`; COSMIC
/// Settings' UI labels it "Comfortable".
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Density {
    Compact,
    /// COSMIC's default, and the miss default: an unreadable store
    /// keeps the Standard rhythm.
    #[default]
    Standard,
    Spacious,
}

/// The style store key, in the per-polarity theme store the accent
/// also reads.
const CORNER_RADII_KEY: &str = "corner_radii";

/// The toolkit config id and the density key: a v1 store, two rungs
/// (user, system), no middle (record §3.3).
const TK_ID: &str = "com.system76.CosmicTk";
const DENSITY_KEY: &str = "interface_density";

/// The desktop's corner style, or `None` on a total ladder miss (with
/// one aggregated diagnostic naming every rung); the caller keeps the
/// Round default.
pub fn style() -> Option<Style> {
    let (value, missed) = style_at(user_cosmic_root().as_deref(), Path::new(SYSTEM_COSMIC_ROOT));
    if value.is_none() {
        eprintln!(
            "airlock daemon: no readable COSMIC corner style ({}); the card keeps the Round radius",
            missed.join(", ")
        );
    }
    value
}

/// The style answer over explicit store roots: the testable core of
/// [`style`], the accent ladder's shape.
fn style_at(user_root: Option<&Path>, system_root: &Path) -> (Option<Style>, Vec<String>) {
    ladder_at(
        user_root,
        system_root,
        THEME_DARK_ID,
        ACCENT_VERSION,
        CORNER_RADII_KEY,
        parse_style,
    )
}

/// The style from one `CornerRadii` file's text: six uniform f32
/// 4-tuples, classified by `radius_m`, the reverse-classifier bands
/// of the three source presets (record §5: Round `radius_m = 16`,
/// SlightlyRound `8`, Square `2`). The per-corner tuples are uniform
/// in every COSMIC preset; a non-uniform file classifies by its TL
/// corner. Any miss (no `radius_m` line, wrong shape, non-finite) is
/// `None`, never a panic.
fn parse_style(text: &str) -> Option<Style> {
    let tuple = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("radius_m:"))?
        .trim()
        .strip_prefix('(')?;
    let tl = tuple.split([',', ')']).next()?.trim().parse::<f32>().ok()?;
    if !tl.is_finite() {
        return None;
    }
    Some(style_of_radius_m(tl))
}

/// The reverse classifier (record §5): ≈16 rounds fully, ≈8 slightly,
/// anything else reads as squared; the bands keep a future preset
/// value honest instead of misfiring to Round.
fn style_of_radius_m(radius_m: f32) -> Style {
    if (14.0..=18.0).contains(&radius_m) {
        Style::Round
    } else if (6.0..=10.0).contains(&radius_m) {
        Style::SlightlyRound
    } else {
        Style::Square
    }
}

/// The desktop's interface density, or `None` on a total ladder miss
/// (with one aggregated diagnostic); the caller keeps the Standard
/// default.
pub fn density() -> Option<Density> {
    let (value, missed) = density_at(user_cosmic_root().as_deref(), Path::new(SYSTEM_COSMIC_ROOT));
    if value.is_none() {
        eprintln!(
            "airlock daemon: no readable COSMIC interface density ({}); the card keeps the Standard rhythm",
            missed.join(", ")
        );
    }
    value
}

/// The density answer over explicit store roots: the testable core of
/// [`density`]. `CosmicTk` is a v1 store, so the ladder holds two
/// rungs: user, system.
fn density_at(user_root: Option<&Path>, system_root: &Path) -> (Option<Density>, Vec<String>) {
    ladder_at(user_root, system_root, TK_ID, 1, DENSITY_KEY, parse_density)
}

/// The density from one file's text: the bare RON enum variant
/// (`Compact` / `Standard` / `Spacious`, whitespace-padded as files
/// are, record §3.3). Anything else is `None`, never a panic.
fn parse_density(text: &str) -> Option<Density> {
    match text.trim() {
        "Compact" => Some(Density::Compact),
        "Standard" => Some(Density::Standard),
        "Spacious" => Some(Density::Spacious),
        _ => None,
    }
}

// --- The interface-font follow ---------------------------------------------
//
// The card's typeface follows the desktop's chosen interface font,
// family-only (the store carries no size, record §7; the 12-px pin
// has nothing to follow and stands). The store moved two days after
// this machine's cosmic-settings was built (record §3.4): the
// installed vintage keeps `CosmicTk/v1/interface_font`, master reads
// `Theme.<polarity>/v2/font`; Airlock reads the installed vintage
// first, then master, each through the shared ladder, and both miss
// onto the same default constant cosmic-settings itself embeds.

/// The font keys: the toolkit config's installed-vintage key and the
/// per-polarity theme store's master key (record §3.4).
const INTERFACE_FONT_KEY: &str = "interface_font";
const THEME_FONT_KEY: &str = "font";

/// The floor when both vintages miss: `cosmic-theme`'s own
/// `DEFAULT_FONT_FAMILY` (record §3.4), the family a default desktop
/// shapes even with no font-store file.
const DEFAULT_INTERFACE_FONT: &str = "Open Sans";

/// The desktop's interface font family, or [`DEFAULT_INTERFACE_FONT`]
/// on a total ladder miss (with one aggregated diagnostic naming every
/// rung), the `typography` follow's answer, family-only.
pub fn interface_font(dark: bool) -> String {
    let (value, missed) = interface_font_at(
        user_cosmic_root().as_deref(),
        Path::new(SYSTEM_COSMIC_ROOT),
        dark,
    );
    value.unwrap_or_else(|| {
        eprintln!(
            "airlock daemon: no readable COSMIC interface font ({}); the card paints {DEFAULT_INTERFACE_FONT}",
            missed.join(", ")
        );
        DEFAULT_INTERFACE_FONT.to_owned()
    })
}

/// The interface-font answer over explicit store roots: the testable
/// core of [`interface_font`], the accent ladder's shape twice: the
/// installed vintage's `CosmicTk` rungs first, then the per-polarity
/// theme store's (first-wins across the two, per the chunk's pinned
/// order). `None` only when every rung of both missed.
fn interface_font_at(
    user_root: Option<&Path>,
    system_root: &Path,
    dark: bool,
) -> (Option<String>, Vec<String>) {
    let (installed, mut missed) = ladder_at(
        user_root,
        system_root,
        TK_ID,
        1,
        INTERFACE_FONT_KEY,
        parse_font_family,
    );
    if installed.is_some() {
        return (installed, missed);
    }
    let (master, master_missed) = ladder_at(
        user_root,
        system_root,
        if dark { THEME_DARK_ID } else { THEME_LIGHT_ID },
        ACCENT_VERSION,
        THEME_FONT_KEY,
        parse_font_family,
    );
    missed.extend(master_missed);
    (master, missed)
}

/// The family from one `FontConfig` file's `family:` line: the one
/// field the follow reads. The disk shape beyond the quoted string is
/// source-verified, never seen on disk (record §3.4's honest silence):
/// the parse takes the quoted RON string and nothing else, so an
/// unquoted or absent line is a miss, never a guess.
fn parse_font_family(text: &str) -> Option<String> {
    let value = text.lines().find_map(|line| {
        line.trim()
            .strip_prefix("family:")
            .map(|rest| rest.trim().trim_end_matches(','))
    })?;
    let family = value
        .strip_prefix('"')
        .and_then(|inner| inner.strip_suffix('"'))?;
    (!family.is_empty()).then(|| family.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- parse -----------------------------------------------------------

    #[test]
    fn parse_preference_accepts_trimmed_true_and_false() {
        assert_eq!(parse_preference(b"true"), Some(true));
        assert_eq!(parse_preference(b"false"), Some(false));
        // Files carry padding: a trailing newline, surrounding spaces.
        assert_eq!(parse_preference(b"true\n"), Some(true));
        assert_eq!(parse_preference(b"  false\r\n"), Some(false));
        assert_eq!(parse_preference(b"\n\ttrue \n"), Some(true));
    }

    #[test]
    fn parse_preference_rejects_garbage_and_empty() {
        assert_eq!(parse_preference(b""), None);
        assert_eq!(parse_preference(b"yes"), None);
        // RON bools are lowercase; case variants are not answers.
        assert_eq!(parse_preference(b"TRUE"), None);
        assert_eq!(parse_preference(b"true false"), None);
        assert_eq!(parse_preference(b"1"), None);
        // Non-UTF-8 bytes, like every other miss, are None, no panic.
        assert_eq!(parse_preference(&[0xFF, 0xFE]), None);
    }

    // --- path priority ---------------------------------------------------

    /// Unique disposable directory (no tempfile dependency).
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "airlock-theme-{tag}-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            ));
            std::fs::create_dir_all(&path).expect("create temp dir");
            TempDir(path)
        }

        /// Writes `body` at `<dir>/is_dark` and returns that path.
        fn is_dark(&self, body: &[u8]) -> PathBuf {
            let path = self.0.join("is_dark");
            std::fs::write(&path, body).expect("write fixture");
            path
        }

        /// Writes one store rung at `<dir>/<id>/v<version>/<key>`.
        fn rung(&self, id: &str, version: u32, key: &str, body: &str) {
            let dir = self.0.join(id).join(format!("v{version}"));
            std::fs::create_dir_all(&dir).expect("create rung dir");
            std::fs::write(dir.join(key), body).expect("write rung");
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn the_user_preference_wins_over_the_system_default() {
        let user_dir = TempDir::new("user-wins");
        let system_dir = TempDir::new("user-wins-system");
        let user = user_dir.is_dark(b"false\n");
        let system = system_dir.is_dark(b"true\n");
        assert_eq!(
            preference_at(Some(&user), &system),
            Some(false),
            "the user's answer is the answer"
        );
    }

    #[test]
    fn an_absent_user_file_falls_back_to_the_system_default() {
        let user_dir = TempDir::new("user-absent");
        let system_dir = TempDir::new("user-absent-system");
        let user = user_dir.0.join("is_dark"); // never written
        let system = system_dir.is_dark(b"true\n");
        assert_eq!(preference_at(Some(&user), &system), Some(true));
    }

    #[test]
    fn a_garbage_user_file_does_not_poison_the_system_default() {
        let user_dir = TempDir::new("user-garbage");
        let system_dir = TempDir::new("user-garbage-system");
        let user = user_dir.is_dark(b"banana");
        let system = system_dir.is_dark(b"false");
        assert_eq!(preference_at(Some(&user), &system), Some(false));
    }

    #[test]
    fn a_total_miss_is_none() {
        let user_dir = TempDir::new("total-miss");
        let system_dir = TempDir::new("total-miss-system");
        let user = user_dir.0.join("is_dark"); // never written
        let system = system_dir.0.join("is_dark"); // never written
        assert_eq!(preference_at(Some(&user), &system), None);
        assert_eq!(preference_at(None, &system), None, "no user path at all");
    }

    // --- accent decode ----------------------------------------------------

    /// The system Dark v2 accent file, as the store record quoted it
    /// (cosmic-appearance-stores.md §3.1): the v2 serialization, every
    /// field a `#RRGGBBAA` string. The record elides nine of the twelve
    /// `Component` fields; the decoder reads only `base`, and the quoted
    /// `disabled_border` rides along as the no-confusion guard.
    const V2_ACCENT_DARK: &str = r##"(
    base: "#63D0DFFF",
    hover: "#63BAC6FF",
    disabled_border: "#63D0DF80",
)"##;

    /// This machine's live accent: the user Dark v1 `base` line, quoted
    /// by the record (§3.1), the v1 serialization, named f32s. The
    /// values are 231/156/254 over 255: the purple this desktop has
    /// carried since v1, reachable only through the middle rung.
    const V1_ACCENT_PURPLE: &str =
        "base: (red: 0.9058823, green: 0.6117647, blue: 0.99607843, alpha: 1.0),";

    /// The user Light v2 accent `base`, quoted by the record (§3.1):
    /// this desktop runs purple-on-dark, dark-teal-on-light.
    const V2_ACCENT_LIGHT: &str = "base: \"#00525AFF\",";

    /// A user v2 rung the fixtures control: no real store carries this
    /// value, so a ladder test reading it proves the rung, not the value.
    const V2_ACCENT_MARKER: &str = "base: \"#010203FF\",";

    #[test]
    fn accent_decode_reads_the_v2_hex_fixtures() {
        assert_eq!(parse_accent_base(V2_ACCENT_DARK), Some(0x63_D0_DF));
        assert_eq!(parse_accent_base(V2_ACCENT_LIGHT), Some(0x00_52_5A));
    }

    #[test]
    fn accent_decode_reads_the_v1_f32_fixture() {
        assert_eq!(parse_accent_base(V1_ACCENT_PURPLE), Some(0xE7_9C_FE));
    }

    #[test]
    fn accent_decode_discards_alpha_in_both_encodings() {
        // Followed colors are forced opaque: the v2 hex's alpha byte and
        // the v1 `alpha` field are parsed then dropped; the band never
        // inherits translucency from the store.
        assert_eq!(
            parse_accent_base("base: \"#63D0DF80\",\n"),
            Some(0x63_D0_DF)
        );
        assert_eq!(
            parse_accent_base(
                "base: (red: 0.9058823, green: 0.6117647, blue: 0.99607843, alpha: 0.5),"
            ),
            Some(0xE7_9C_FE)
        );
    }

    #[test]
    fn accent_decode_is_lenient_about_case_and_the_hash_only() {
        // The store writes `#RRGGBBAA` uppercase; the digits are the
        // value, so case and the sigil are not the answer's shape.
        assert_eq!(parse_accent_base("base: \"63d0df\",\n"), Some(0x63_D0_DF));
        assert_eq!(
            parse_accent_base("base: \"#63d0dfff\",\n"),
            Some(0x63_D0_DF)
        );
    }

    #[test]
    fn accent_decode_rejects_garbage_without_panicking() {
        for text in [
            "",                                // empty file
            "hover: \"#63D0DFFF\",\n",         // no base field at all
            "base: \"#63D0D\",\n",             // 5 digits
            "base: \"#63D0DFF\",\n",           // 7 digits
            "base: \"#63D0DFGG\",\n",          // not hex
            "base: \"#63D0DFFF,\n",            // unterminated quote
            "base: \"\",\n",                   // empty string
            "base: 0.5,\n",                    // neither encoding
            "base: (red: 0.5, green: 0.5),\n", // missing blue
            "base: (red: banana, green: 0.5, blue: 0.5),\n",
            "base: (red: NaN, green: 0.5, blue: 0.5),\n", // non-finite
            "base: (red: inf, green: 0.5, blue: 0.5),\n", // non-finite
        ] {
            assert_eq!(
                parse_accent_base(text),
                None,
                "garbage must be a miss, never a panic: {text:?}"
            );
        }
    }

    // --- accent ladder ----------------------------------------------------

    #[test]
    fn the_ladder_prefers_user_v2() {
        let user = TempDir::new("ladder-u2");
        let system = TempDir::new("ladder-u2-system");
        user.rung(THEME_DARK_ID, 2, ACCENT_KEY, V2_ACCENT_MARKER);
        user.rung(THEME_DARK_ID, 1, ACCENT_KEY, V1_ACCENT_PURPLE);
        system.rung(THEME_DARK_ID, 2, ACCENT_KEY, V2_ACCENT_DARK);
        let (value, _) = accent_base_at(Some(&user.0), &system.0, true);
        assert_eq!(value, Some(0x01_02_03), "user v2 is the first rung");
    }

    #[test]
    fn user_v1_beats_system_v2() {
        // The live-purple rule (record §2): this machine's user v2 store
        // has no accent, so the v1 purple is the answer; the middle
        // rung is load-bearing, never skipped for the simpler ladder.
        let user = TempDir::new("ladder-u1");
        let system = TempDir::new("ladder-u1-system");
        user.rung(THEME_DARK_ID, 1, ACCENT_KEY, V1_ACCENT_PURPLE);
        system.rung(THEME_DARK_ID, 2, ACCENT_KEY, V2_ACCENT_DARK);
        let (value, _) = accent_base_at(Some(&user.0), &system.0, true);
        assert_eq!(value, Some(0xE7_9C_FE), "user v1 outranks system v2");
    }

    #[test]
    fn a_garbage_user_v2_falls_through_to_v1() {
        // A rung that exists but does not parse is a miss, the ladder's
        // own `preference_at` rule: garbage never poisons, the next rung
        // serves.
        let user = TempDir::new("ladder-garbage");
        let system = TempDir::new("ladder-garbage-system");
        user.rung(THEME_DARK_ID, 2, ACCENT_KEY, "base: \"not-a-color\",\n");
        user.rung(THEME_DARK_ID, 1, ACCENT_KEY, V1_ACCENT_PURPLE);
        let (value, _) = accent_base_at(Some(&user.0), &system.0, true);
        assert_eq!(value, Some(0xE7_9C_FE));
    }

    #[test]
    fn an_absent_user_store_falls_to_the_system_default() {
        let user = TempDir::new("ladder-sys");
        let system = TempDir::new("ladder-sys-system");
        system.rung(THEME_DARK_ID, 2, ACCENT_KEY, V2_ACCENT_DARK);
        let (value, _) = accent_base_at(Some(&user.0), &system.0, true);
        assert_eq!(value, Some(0x63_D0_DF));
        let (value, _) = accent_base_at(None, &system.0, true);
        assert_eq!(value, Some(0x63_D0_DF), "no user root at all");
    }

    #[test]
    fn a_total_ladder_miss_names_every_rung() {
        let user = TempDir::new("ladder-miss");
        let system = TempDir::new("ladder-miss-system");
        let (value, missed) = accent_base_at(Some(&user.0), &system.0, true);
        assert_eq!(value, None);
        assert_eq!(
            missed,
            vec![
                format!("user {THEME_DARK_ID}/v2/{ACCENT_KEY}"),
                format!("user {THEME_DARK_ID}/v1/{ACCENT_KEY}"),
                format!("system {THEME_DARK_ID}/v2/{ACCENT_KEY}"),
            ],
            "the one aggregated diagnostic names every rung it tried"
        );
    }

    #[test]
    fn each_polarity_reads_its_own_store() {
        // Per-polarity accents are real (record §3.1): the dark and
        // light stores hold different values on this very machine.
        let user = TempDir::new("ladder-polarity");
        let system = TempDir::new("ladder-polarity-system");
        user.rung(THEME_DARK_ID, 2, ACCENT_KEY, V2_ACCENT_DARK);
        user.rung(THEME_LIGHT_ID, 2, ACCENT_KEY, V2_ACCENT_LIGHT);
        let (dark, _) = accent_base_at(Some(&user.0), &system.0, true);
        let (light, _) = accent_base_at(Some(&user.0), &system.0, false);
        assert_eq!(dark, Some(0x63_D0_DF));
        assert_eq!(light, Some(0x00_52_5A));
    }

    // --- container decode (background.base / background.on) --------------

    /// This machine's user Dark v2 `background` file, whole
    /// (2026-11-29): a `Container`. Its nested `component` block carries
    /// its own `base` and `on` one depth deeper, so the first `on:` in
    /// the file is the nested one; only the top-level pair answers.
    const V2_BACKGROUND_DARK: &str = r##"(
    base: "#2B2E34FF",
    component: (
        base: "#40434AFF",
        hover: "#53565CFF",
        pressed: "#66696EFF",
        selected: "#53565CFF",
        selected_text: "#E79CFEFF",
        focus: "#E79CFEFF",
        divider: "#E4EFFF33",
        on: "#E4EFFFFF",
        disabled: "#40434A80",
        on_disabled: "#E4EFFFA6",
        border: "#BEBEBEFF",
        disabled_border: "#BEBEBE80",
    ),
    divider: "#4A4F58FF",
    on: "#C8D5E8FF",
    small_widget: "#3B3B3B40",
)"##;

    /// The same pair in the v1 serialization on one line each, the
    /// shape the store record quoted for the accent: every color a
    /// named f32 tuple (`on` is 200, 213, 232 over 255).
    const V1_BACKGROUND_ONE_LINE: &str = r#"(
    base: (red: 0.16862746, green: 0.18039216, blue: 0.20392157, alpha: 1.0),
    on: (red: 0.7843137, green: 0.8352941, blue: 0.9098039, alpha: 1.0),
)"#;

    /// This machine's user Dark v1 `background` file, whole: the same
    /// container in the older serialization, where the printer puts
    /// one channel per line and every tuple runs across five. The v1
    /// `on` (181, 193, 212) is the theme before its text color was
    /// raised; the v2 file above shadows it on the ladder.
    const V1_BACKGROUND_DARK: &str = r#"(
    base: (
        red: 0.16862746,
        green: 0.18039216,
        blue: 0.20392157,
        alpha: 1.0,
    ),
    component: (
        base: (
            red: 0.2518316,
            green: 0.2643822,
            blue: 0.28942513,
            alpha: 1.0,
        ),
        hover: (
            red: 0.3266484,
            green: 0.33794397,
            blue: 0.36048257,
            alpha: 1.0,
        ),
        pressed: (
            red: 0.40146527,
            green: 0.41150576,
            blue: 0.43154007,
            alpha: 1.0,
        ),
        selected: (
            red: 0.3266484,
            green: 0.33794397,
            blue: 0.36048257,
            alpha: 1.0,
        ),
        selected_text: (
            red: 0.9058823,
            green: 0.6117647,
            blue: 0.99607843,
            alpha: 1.0,
        ),
        focus: (
            red: 0.9058823,
            green: 0.6117647,
            blue: 0.99607843,
            alpha: 1.0,
        ),
        divider: (
            red: 0.80921215,
            green: 0.86076474,
            blue: 0.93611616,
            alpha: 0.2,
        ),
        on: (
            red: 0.80921215,
            green: 0.86076474,
            blue: 0.93611616,
            alpha: 1.0,
        ),
        disabled: (
            red: 0.2518316,
            green: 0.2643822,
            blue: 0.28942513,
            alpha: 0.5,
        ),
        on_disabled: (
            red: 0.80921215,
            green: 0.86076474,
            blue: 0.93611616,
            alpha: 0.65,
        ),
        border: (
            red: 0.7432059,
            green: 0.7432059,
            blue: 0.7432057,
            alpha: 1.0,
        ),
        disabled_border: (
            red: 0.7432059,
            green: 0.7432059,
            blue: 0.7432057,
            alpha: 0.5,
        ),
    ),
    divider: (
        red: 0.2764941,
        green: 0.29597104,
        blue: 0.32950383,
        alpha: 1.0,
    ),
    on: (
        red: 0.70796055,
        green: 0.7582865,
        blue: 0.8318329,
        alpha: 1.0,
    ),
    small_widget: (
        red: 0.23260304,
        green: 0.2326031,
        blue: 0.23260301,
        alpha: 0.25,
    ),
)"#;

    /// A v2 `Container` from its two colors, the nested block left out:
    /// the ladder pins read the rung, not the shape.
    fn v2_container(base: &str, on: &str) -> String {
        format!("(\n    base: \"{base}\",\n    on: \"{on}\",\n)\n")
    }

    #[test]
    fn container_decode_reads_the_real_v2_file() {
        // The first `base:` is the right one and the first `on:` is
        // not (it sits inside `component`): the top-level pair answers.
        assert_eq!(
            parse_container(V2_BACKGROUND_DARK),
            Some((0x2B_2E_34, 0xC8_D5_E8))
        );
    }

    #[test]
    fn container_decode_reads_the_one_line_v1_tuples() {
        assert_eq!(
            parse_container(V1_BACKGROUND_ONE_LINE),
            Some((0x2B_2E_34, 0xC8_D5_E8))
        );
    }

    #[test]
    fn container_decode_reads_the_real_v1_file() {
        // The older printer's shape: every tuple opens on its field's
        // line and closes four lines later, the nested ones included.
        assert_eq!(
            parse_container(V1_BACKGROUND_DARK),
            Some((0x2B_2E_34, 0xB5_C1_D4))
        );
    }

    #[test]
    fn container_decode_never_leaks_the_nested_component() {
        // The nested pair is the widgets' colors, never the window's: a
        // container missing either top-level field is a miss even
        // though `component` carries one.
        for text in [
            "(\n    component: (\n        base: \"#40434AFF\",\n        on: \"#E4EFFFFF\",\n    ),\n    on: \"#C8D5E8FF\",\n)\n",
            "(\n    base: \"#2B2E34FF\",\n    component: (\n        base: \"#40434AFF\",\n        on: \"#E4EFFFFF\",\n    ),\n)\n",
        ] {
            assert_eq!(
                parse_container(text),
                None,
                "the nested pair never answers: {text:?}"
            );
        }
    }

    #[test]
    fn container_decode_is_lenient_about_case_and_the_hash_only() {
        assert_eq!(
            parse_container("(\n    base: \"2b2e34\",\n    on: \"#c8d5e8ff\",\n)\n"),
            Some((0x2B_2E_34, 0xC8_D5_E8))
        );
    }

    #[test]
    fn container_decode_discards_alpha_in_both_encodings() {
        // Followed colors are forced opaque: the solid card owns its
        // alpha byte, whichever serialization the store carries.
        assert_eq!(
            parse_container("(\n    base: \"#2B2E3480\",\n    on: \"#C8D5E800\",\n)\n"),
            Some((0x2B_2E_34, 0xC8_D5_E8))
        );
        assert_eq!(
            parse_container(&V1_BACKGROUND_ONE_LINE.replace("alpha: 1.0", "alpha: 0.5")),
            Some((0x2B_2E_34, 0xC8_D5_E8))
        );
    }

    #[test]
    fn container_decode_ignores_parens_inside_quotes() {
        // Only structure moves the depth: a paren inside a quoted value
        // is text, so an unbalanced one cannot push the top-level pair
        // out of reach or pull a nested field up to depth 1.
        assert_eq!(
            parse_container(
                "(\n    name: \"Pop (dark\",\n    component: (\n        on: \"#E4EFFFFF\",\n    ),\n    base: \"#2B2E34FF\",\n    on: \"#C8D5E8FF\",\n)\n",
            ),
            Some((0x2B_2E_34, 0xC8_D5_E8))
        );
    }

    #[test]
    fn container_garbage_is_a_miss_never_a_panic() {
        for text in [
            "",                                                                  // empty file
            "(\n    base: \"#2B2E34FF\",\n)\n",                                  // no on
            "(\n    on: \"#C8D5E8FF\",\n)\n",                                    // no base
            "(\n    base: \"#2B2E3\",\n    on: \"#C8D5E8FF\",\n)\n",             // 5 digits
            "(\n    base: \"#2B2E34F\",\n    on: \"#C8D5E8FF\",\n)\n",           // 7 digits
            "(\n    base: \"#2B2E34GG\",\n    on: \"#C8D5E8FF\",\n)\n",          // not hex
            "(\n    base: \"#2B2E34FF,\n    on: \"#C8D5E8FF\",\n)\n", // unterminated quote
            "(\n    base: \"\",\n    on: \"#C8D5E8FF\",\n)\n",        // empty string
            "(\n    base: 0.5,\n    on: \"#C8D5E8FF\",\n)\n",         // neither encoding
            "(\n    base: (red: 0.5, green: 0.5),\n    on: \"#C8D5E8FF\",\n)\n", // missing blue
            "(\n    base: (red: banana, green: 0.5, blue: 0.5),\n    on: \"#C8D5E8FF\",\n)\n",
            "(\n    base: (red: NaN, green: 0.5, blue: 0.5),\n    on: \"#C8D5E8FF\",\n)\n", // non-finite
            "(\n    base: (red: inf, green: 0.5, blue: 0.5),\n    on: \"#C8D5E8FF\",\n)\n", // non-finite
            "(\n    base: (\n        red: 0.5,\n        green: 0.5,\n        blue: 0.5,\n", // tuple never closes
        ] {
            assert_eq!(
                parse_container(text),
                None,
                "garbage must be a miss, never a panic: {text:?}"
            );
        }
    }

    // --- container ladder --------------------------------------------------

    #[test]
    fn the_container_ladder_prefers_user_v2_then_v1_then_system() {
        // The accent's ladder, unchanged: user v2, then user v1, then
        // system v2.
        let user = TempDir::new("container-u2");
        let system = TempDir::new("container-u2-system");
        user.rung(
            THEME_DARK_ID,
            2,
            CONTAINER_KEY,
            &v2_container("#010203FF", "#040506FF"),
        );
        user.rung(THEME_DARK_ID, 1, CONTAINER_KEY, V1_BACKGROUND_ONE_LINE);
        system.rung(THEME_DARK_ID, 2, CONTAINER_KEY, V2_BACKGROUND_DARK);
        let (value, _) = container_base_at(Some(&user.0), &system.0, true);
        assert_eq!(
            value,
            Some((0x01_02_03, 0x04_05_06)),
            "user v2 is the first rung"
        );

        let user = TempDir::new("container-u1");
        let system = TempDir::new("container-u1-system");
        user.rung(THEME_DARK_ID, 1, CONTAINER_KEY, V1_BACKGROUND_DARK);
        system.rung(
            THEME_DARK_ID,
            2,
            CONTAINER_KEY,
            &v2_container("#010203FF", "#040506FF"),
        );
        let (value, _) = container_base_at(Some(&user.0), &system.0, true);
        assert_eq!(
            value,
            Some((0x2B_2E_34, 0xB5_C1_D4)),
            "user v1 outranks system v2"
        );

        let user = TempDir::new("container-garbage");
        let system = TempDir::new("container-garbage-system");
        user.rung(
            THEME_DARK_ID,
            2,
            CONTAINER_KEY,
            "(\n    base: \"#2B2E34FF\",\n)\n",
        );
        user.rung(THEME_DARK_ID, 1, CONTAINER_KEY, V1_BACKGROUND_ONE_LINE);
        let (value, _) = container_base_at(Some(&user.0), &system.0, true);
        assert_eq!(
            value,
            Some((0x2B_2E_34, 0xC8_D5_E8)),
            "a user v2 rung that does not parse is a miss, and v1 serves"
        );

        let user = TempDir::new("container-sys");
        let system = TempDir::new("container-sys-system");
        system.rung(THEME_DARK_ID, 2, CONTAINER_KEY, V2_BACKGROUND_DARK);
        let (value, _) = container_base_at(Some(&user.0), &system.0, true);
        assert_eq!(
            value,
            Some((0x2B_2E_34, 0xC8_D5_E8)),
            "an absent user store falls to system"
        );
        let (value, _) = container_base_at(None, &system.0, true);
        assert_eq!(value, Some((0x2B_2E_34, 0xC8_D5_E8)), "no user root at all");
    }

    #[test]
    fn a_total_container_miss_names_every_rung() {
        let user = TempDir::new("container-miss");
        let system = TempDir::new("container-miss-system");
        let (value, missed) = container_base_at(Some(&user.0), &system.0, true);
        assert_eq!(value, None);
        assert_eq!(
            missed,
            vec![
                format!("user {THEME_DARK_ID}/v2/{CONTAINER_KEY}"),
                format!("user {THEME_DARK_ID}/v1/{CONTAINER_KEY}"),
                format!("system {THEME_DARK_ID}/v2/{CONTAINER_KEY}"),
            ],
            "the one aggregated diagnostic names every rung it tried"
        );
    }

    #[test]
    fn each_polarity_reads_its_own_container_store() {
        // Per-polarity containers are as real as the accents: this
        // machine's Light v2 pair (215, 215, 215 over 6, 6, 6) beside
        // its Dark one.
        let user = TempDir::new("container-polarity");
        let system = TempDir::new("container-polarity-system");
        user.rung(THEME_DARK_ID, 2, CONTAINER_KEY, V2_BACKGROUND_DARK);
        user.rung(
            THEME_LIGHT_ID,
            2,
            CONTAINER_KEY,
            &v2_container("#D7D7D7FF", "#060606FF"),
        );
        let (dark, _) = container_base_at(Some(&user.0), &system.0, true);
        let (light, _) = container_base_at(Some(&user.0), &system.0, false);
        assert_eq!(dark, Some((0x2B_2E_34, 0xC8_D5_E8)));
        assert_eq!(light, Some((0xD7_D7_D7, 0x06_06_06)));
    }

    #[test]
    fn container_reads_never_create_directories() {
        // The accent ladder's read-only rule, pinned for this read too:
        // Airlock observes the stores and never creates them.
        let base = TempDir::new("container-readonly");
        let user = base.0.join("user-cosmic");
        let system = base.0.join("system-cosmic");
        let (value, missed) = container_base_at(Some(&user), &system, true);
        assert_eq!(value, None);
        assert_eq!(missed.len(), 3, "three rungs tried, three misses");
        assert!(!user.exists(), "no user store directory was created");
        assert!(!system.exists(), "no system store directory was created");
    }

    // --- frosted follows (cosmic-glass G2) --------------------------------

    /// This machine's user Dark v2 `transparent_background` (2026-11-29):
    /// the `background` container's shape, the top-level `base` at the
    /// frosted alpha `F0` (0.94 through the byte rule). The nested
    /// `component.base` keeps its own opaque alpha.
    fn v2_transparent_background_dark() -> String {
        V2_BACKGROUND_DARK.replacen("#2B2E34FF", "#2B2E34F0", 1)
    }

    /// The same container in the v1 printer's shape, the top-level
    /// `base` at `alpha: 0.94` across five lines.
    const V1_TRANSPARENT_BACKGROUND_DARK: &str = r#"(
    base: (
        red: 0.16862746,
        green: 0.18039216,
        blue: 0.20392157,
        alpha: 0.94,
    ),
    component: (
        base: (
            red: 0.2518316,
            green: 0.2643822,
            blue: 0.28942513,
            alpha: 1.0,
        ),
    ),
    on: (
        red: 0.7843137,
        green: 0.8352941,
        blue: 0.9098039,
        alpha: 1.0,
    ),
)"#;

    #[test]
    fn frosted_alpha_decode_reads_the_real_v2_file() {
        // The top-level `base` answers (F0); the nested `component.base`
        // is opaque (FF), so the pin also proves the nested one never
        // leaks.
        assert_eq!(
            parse_frosted_alpha(&v2_transparent_background_dark()),
            Some(0xF0)
        );
    }

    #[test]
    fn frosted_alpha_decode_reads_the_system_v2_base() {
        // The system dark store's `transparent_background.base`
        // (2026-11-29): the factory default, `Medium` at 0.76154.
        assert_eq!(
            parse_frosted_alpha("(\n    base: \"#1B1B1BC2\",\n    on: \"#EAEAEAFF\",\n)\n"),
            Some(0xC2)
        );
    }

    #[test]
    fn frosted_alpha_decode_reads_the_v1_tuple_in_both_printer_shapes() {
        assert_eq!(
            parse_frosted_alpha(V1_TRANSPARENT_BACKGROUND_DARK),
            Some(0xF0)
        );
        assert_eq!(
            parse_frosted_alpha(
                "base: (red: 0.16862746, green: 0.18039216, blue: 0.20392157, alpha: 0.94),"
            ),
            Some(0xF0)
        );
    }

    #[test]
    fn frosted_alpha_decode_is_a_miss_on_garbage_never_a_panic() {
        for text in [
            "",                                                               // empty file
            "on: \"#C8D5E8FF\",\n",                                           // no base
            "(\n    component: (\n        base: \"#40434AFF\",\n    ),\n)\n", // nested only
            "(\n    base: \"#2B2E34\",\n)\n", // 6 digits: no alpha pair
            "(\n    base: \"#2B2E34F\",\n)\n", // 7 digits
            "(\n    base: \"#2B2E34GG\",\n)\n", // not hex
            "(\n    base: \"#2B2E34F0,\n)\n", // unterminated quote
            "(\n    base: 0.94,\n)\n",        // neither encoding
            "base: (red: 0.5, green: 0.5, blue: 0.5),\n", // no alpha
            "base: (red: 0.5, green: 0.5, blue: 0.5, alpha: banana),\n",
            "base: (red: 0.5, green: 0.5, blue: 0.5, alpha: NaN),\n", // non-finite
            "base: (red: 0.5, green: 0.5, blue: 0.5, alpha: inf),\n", // non-finite
        ] {
            assert_eq!(
                parse_frosted_alpha(text),
                None,
                "garbage must be a miss, never a panic: {text:?}"
            );
        }
    }

    #[test]
    fn the_frosted_flag_reads_true_and_false_over_the_ladder() {
        let user = TempDir::new("frosted-flag-ladder");
        let system = TempDir::new("frosted-flag-ladder-system");
        user.rung(THEME_DARK_ID, 2, FROSTED_SYSTEM_INTERFACE_KEY, "true\n");
        system.rung(THEME_DARK_ID, 2, FROSTED_SYSTEM_INTERFACE_KEY, "false\n");
        let (value, missed) = frosted_system_interface_at(Some(&user.0), &system.0, true);
        assert_eq!(
            (value, missed),
            (Some(true), Vec::new()),
            "user v2 is the first rung"
        );

        // The real file is the three bytes `tru` + `e`, no newline.
        user.rung(THEME_DARK_ID, 2, FROSTED_SYSTEM_INTERFACE_KEY, "false");
        let (value, _) = frosted_system_interface_at(Some(&user.0), &system.0, true);
        assert_eq!(value, Some(false), "the unpadded bool parses");

        // A rung that exists but does not parse is a miss; v1 serves.
        user.rung(THEME_DARK_ID, 2, FROSTED_SYSTEM_INTERFACE_KEY, "yes");
        user.rung(THEME_DARK_ID, 1, FROSTED_SYSTEM_INTERFACE_KEY, "false\n");
        let (value, _) = frosted_system_interface_at(Some(&user.0), &system.0, true);
        assert_eq!(value, Some(false), "garbage falls through to user v1");

        let absent = TempDir::new("frosted-flag-absent");
        let (value, _) = frosted_system_interface_at(Some(&absent.0), &system.0, true);
        assert_eq!(value, Some(false), "an absent user store falls to system");
        let (value, _) = frosted_system_interface_at(None, &system.0, true);
        assert_eq!(value, Some(false), "no user root at all");
    }

    #[test]
    fn a_total_frosted_flag_miss_is_none_and_names_every_rung() {
        let user = TempDir::new("frosted-flag-miss");
        let system = TempDir::new("frosted-flag-miss-system");
        let (value, missed) = frosted_system_interface_at(Some(&user.0), &system.0, true);
        assert_eq!(value, None);
        assert_eq!(
            missed,
            vec![
                format!("user {THEME_DARK_ID}/v2/{FROSTED_SYSTEM_INTERFACE_KEY}"),
                format!("user {THEME_DARK_ID}/v1/{FROSTED_SYSTEM_INTERFACE_KEY}"),
                format!("system {THEME_DARK_ID}/v2/{FROSTED_SYSTEM_INTERFACE_KEY}"),
            ],
            "the one aggregated diagnostic names every rung it tried"
        );
    }

    #[test]
    fn the_frosted_alpha_reads_the_ladder_user_v2_then_v1_then_system() {
        let user = TempDir::new("frosted-alpha-ladder");
        let system = TempDir::new("frosted-alpha-ladder-system");
        user.rung(
            THEME_DARK_ID,
            2,
            TRANSPARENT_BACKGROUND_KEY,
            &v2_transparent_background_dark(),
        );
        system.rung(
            THEME_DARK_ID,
            2,
            TRANSPARENT_BACKGROUND_KEY,
            "(\n    base: \"#1B1B1BC2\",\n)\n",
        );
        let (value, missed) = frosted_alpha_at(Some(&user.0), &system.0, true);
        assert_eq!(
            (value, missed),
            (Some(0xF0), Vec::new()),
            "user v2 is the first rung"
        );

        let user = TempDir::new("frosted-alpha-v1");
        user.rung(
            THEME_DARK_ID,
            1,
            TRANSPARENT_BACKGROUND_KEY,
            V1_TRANSPARENT_BACKGROUND_DARK,
        );
        let (value, _) = frosted_alpha_at(Some(&user.0), &system.0, true);
        assert_eq!(value, Some(0xF0), "user v1 outranks system v2");

        let user = TempDir::new("frosted-alpha-garbage");
        user.rung(
            THEME_DARK_ID,
            2,
            TRANSPARENT_BACKGROUND_KEY,
            "base: 0.94,\n",
        );
        user.rung(
            THEME_DARK_ID,
            1,
            TRANSPARENT_BACKGROUND_KEY,
            V1_TRANSPARENT_BACKGROUND_DARK,
        );
        let (value, _) = frosted_alpha_at(Some(&user.0), &system.0, true);
        assert_eq!(
            value,
            Some(0xF0),
            "a rung that does not parse is a miss, and v1 serves"
        );

        let (value, _) = frosted_alpha_at(None, &system.0, true);
        assert_eq!(value, Some(0xC2), "no user root at all");
    }

    #[test]
    fn each_polarity_reads_its_own_frosted_keys() {
        let user = TempDir::new("frosted-polarity");
        let system = TempDir::new("frosted-polarity-system");
        user.rung(THEME_DARK_ID, 2, FROSTED_SYSTEM_INTERFACE_KEY, "true");
        user.rung(THEME_LIGHT_ID, 2, FROSTED_SYSTEM_INTERFACE_KEY, "false");
        user.rung(
            THEME_DARK_ID,
            2,
            TRANSPARENT_BACKGROUND_KEY,
            &v2_transparent_background_dark(),
        );
        user.rung(
            THEME_LIGHT_ID,
            2,
            TRANSPARENT_BACKGROUND_KEY,
            "(\n    base: \"#F5F5F5A3\",\n)\n",
        );
        let (dark, _) = frosted_system_interface_at(Some(&user.0), &system.0, true);
        let (light, _) = frosted_system_interface_at(Some(&user.0), &system.0, false);
        assert_eq!(dark, Some(true));
        assert_eq!(light, Some(false));
        let (dark, _) = frosted_alpha_at(Some(&user.0), &system.0, true);
        let (light, _) = frosted_alpha_at(Some(&user.0), &system.0, false);
        assert_eq!(dark, Some(0xF0));
        assert_eq!(light, Some(0xA3));
    }

    #[test]
    fn a_frosted_alpha_below_the_floor_is_a_miss_with_its_own_word() {
        // 0x40 is a card more see-through than any desktop answer: the
        // read is a miss (never an invisible card), and the diagnostic
        // says so in its own words beside the rungs that missed.
        let user = TempDir::new("frosted-alpha-floor");
        let system = TempDir::new("frosted-alpha-floor-system");
        user.rung(
            THEME_DARK_ID,
            2,
            TRANSPARENT_BACKGROUND_KEY,
            "(\n    base: \"#2B2E3440\",\n)\n",
        );
        let (value, missed) = frosted_alpha_at(Some(&user.0), &system.0, true);
        assert_eq!(value, None);
        assert_eq!(
            missed,
            vec!["an answered alpha 0x40 is below the 0x80 floor".to_owned()]
        );

        // The floor itself is usable: 0x80 is not below it.
        user.rung(
            THEME_DARK_ID,
            2,
            TRANSPARENT_BACKGROUND_KEY,
            "(\n    base: \"#2B2E3480\",\n)\n",
        );
        assert_eq!(
            frosted_alpha_at(Some(&user.0), &system.0, true).0,
            Some(0x80)
        );

        // A below-floor v1 tuple is a miss by the same word: a hit
        // returns no skipped rungs (the ladder's contract), so the
        // diagnostic carries the floor's word alone.
        let user = TempDir::new("frosted-alpha-floor-v1");
        user.rung(
            THEME_DARK_ID,
            1,
            TRANSPARENT_BACKGROUND_KEY,
            "base: (red: 0.5, green: 0.5, blue: 0.5, alpha: 0.25),\n",
        );
        let (value, missed) = frosted_alpha_at(Some(&user.0), &system.0, true);
        assert_eq!(value, None);
        assert_eq!(
            missed,
            vec!["an answered alpha 0x40 is below the 0x80 floor".to_owned()]
        );
    }

    #[test]
    fn a_total_frosted_alpha_miss_is_none_and_names_every_rung() {
        let user = TempDir::new("frosted-alpha-miss");
        let system = TempDir::new("frosted-alpha-miss-system");
        let (value, missed) = frosted_alpha_at(Some(&user.0), &system.0, true);
        assert_eq!(value, None);
        assert_eq!(
            missed,
            vec![
                format!("user {THEME_DARK_ID}/v2/{TRANSPARENT_BACKGROUND_KEY}"),
                format!("user {THEME_DARK_ID}/v1/{TRANSPARENT_BACKGROUND_KEY}"),
                format!("system {THEME_DARK_ID}/v2/{TRANSPARENT_BACKGROUND_KEY}"),
            ],
            "the one aggregated diagnostic names every rung it tried"
        );
    }

    #[test]
    fn frosted_reads_never_create_directories() {
        // The ladder's read-only rule, pinned for both reads: Airlock
        // observes the stores and never creates them.
        let base = TempDir::new("frosted-readonly");
        let user = base.0.join("user-cosmic");
        let system = base.0.join("system-cosmic");
        assert_eq!(
            frosted_system_interface_at(Some(&user), &system, true).0,
            None
        );
        assert_eq!(frosted_alpha_at(Some(&user), &system, true).0, None);
        assert!(!user.exists(), "no user store directory was created");
        assert!(!system.exists(), "no system store directory was created");
    }

    // --- style read (corner_radii) ----------------------------------------

    /// The system Round preset: the record's §5 row `0 / 4 / 8 / 16 /
    /// 32 / 160` in the store's own serialization (six uniform f32
    /// 4-tuples; only `radius_m` is read).
    const RADII_ROUND: &str = r#"(
    radius_0: (0.0, 0.0, 0.0, 0.0),
    radius_xs: (4.0, 4.0, 4.0, 4.0),
    radius_s: (8.0, 8.0, 8.0, 8.0),
    radius_m: (16.0, 16.0, 16.0, 16.0),
    radius_l: (32.0, 32.0, 32.0, 32.0),
    radius_xl: (160.0, 160.0, 160.0, 160.0),
)"#;

    /// The SlightlyRound preset: `0 / 2 / 8 / 8 / 8 / 8`, so
    /// `radius_m ≈ 8` is the classifier's middle band.
    const RADII_SLIGHTLY_ROUND: &str = r#"(
    radius_0: (0.0, 0.0, 0.0, 0.0),
    radius_xs: (2.0, 2.0, 2.0, 2.0),
    radius_s: (8.0, 8.0, 8.0, 8.0),
    radius_m: (8.0, 8.0, 8.0, 8.0),
    radius_l: (8.0, 8.0, 8.0, 8.0),
    radius_xl: (8.0, 8.0, 8.0, 8.0),
)"#;

    /// This machine's real user file, quoted by the record (§3.2):
    /// Square, every radius a 2, the follow's visible-on-here value.
    const RADII_SQUARE: &str = r#"(
    radius_0: (2.0, 2.0, 2.0, 2.0),
    radius_xs: (2.0, 2.0, 2.0, 2.0),
    radius_s: (2.0, 2.0, 2.0, 2.0),
    radius_m: (2.0, 2.0, 2.0, 2.0),
    radius_l: (2.0, 2.0, 2.0, 2.0),
    radius_xl: (2.0, 2.0, 2.0, 2.0),
)"#;

    #[test]
    fn style_classifies_the_three_source_presets() {
        assert_eq!(parse_style(RADII_ROUND), Some(Style::Round));
        assert_eq!(
            parse_style(RADII_SLIGHTLY_ROUND),
            Some(Style::SlightlyRound)
        );
        // This machine's live file, the Square desktop the follow was
        // ratified against.
        assert_eq!(parse_style(RADII_SQUARE), Some(Style::Square));
    }

    #[test]
    fn a_non_uniform_radius_m_classifies_by_its_tl_corner() {
        // Every COSMIC preset is uniform (record §3.2); the assumption
        // is stated, and a non-uniform file still answers, by TL.
        assert_eq!(
            parse_style("radius_m: (16.0, 2.0, 2.0, 2.0),\n"),
            Some(Style::Round)
        );
        assert_eq!(
            parse_style("radius_m: (2.0, 16.0, 16.0, 16.0),\n"),
            Some(Style::Square)
        );
    }

    #[test]
    fn the_style_classifier_bands_round_slightly_and_else_square() {
        // ≈16 → Round, ≈8 → SlightlyRound, else Square: the record's §5
        // reverse classifier as bands, so a future preset value still
        // lands somewhere honest.
        assert_eq!(style_of_radius_m(14.0), Style::Round);
        assert_eq!(style_of_radius_m(18.0), Style::Round);
        assert_eq!(style_of_radius_m(6.0), Style::SlightlyRound);
        assert_eq!(style_of_radius_m(10.0), Style::SlightlyRound);
        assert_eq!(style_of_radius_m(2.0), Style::Square);
        assert_eq!(style_of_radius_m(5.0), Style::Square);
        assert_eq!(style_of_radius_m(100.0), Style::Square);
    }

    #[test]
    fn style_garbage_is_a_miss_never_a_panic() {
        for text in [
            "",                                  // empty file
            "radius_s: (8.0, 8.0, 8.0, 8.0),\n", // no radius_m line
            "radius_m: (banana, 2.0, 2.0, 2.0),\n",
            "radius_m: (NaN, 2.0, 2.0, 2.0),\n",
            "radius_m: (inf, 2.0, 2.0, 2.0),\n",
            "radius_m: 16.0,\n", // not the store's tuple shape
            "radius_m: (),\n",   // empty tuple
        ] {
            assert_eq!(
                parse_style(text),
                None,
                "garbage must be a miss, never a panic: {text:?}"
            );
        }
    }

    #[test]
    fn the_style_ladder_reads_user_v2_then_v1_then_system() {
        // cosmic-settings writes the style to both polarities' theme
        // stores (record §1), so the read takes one side (Dark, the
        // record's quoted path) through the same v2→v1→system ladder
        // the accent chains.
        let user = TempDir::new("style-u2");
        let system = TempDir::new("style-u2-system");
        user.rung(THEME_DARK_ID, 2, CORNER_RADII_KEY, RADII_SQUARE);
        system.rung(THEME_DARK_ID, 2, CORNER_RADII_KEY, RADII_ROUND);
        let (value, _) = style_at(Some(&user.0), &system.0);
        assert_eq!(value, Some(Style::Square), "user v2 is the first rung");

        // The middle rung is load-bearing here too: this machine's user
        // v1 file is a pre-Square Round leftover that the v2 Square
        // shadows, and a v1-era tweak must outrank the system default.
        let user = TempDir::new("style-u1");
        let system = TempDir::new("style-u1-system");
        user.rung(THEME_DARK_ID, 1, CORNER_RADII_KEY, RADII_SLIGHTLY_ROUND);
        system.rung(THEME_DARK_ID, 2, CORNER_RADII_KEY, RADII_ROUND);
        let (value, _) = style_at(Some(&user.0), &system.0);
        assert_eq!(
            value,
            Some(Style::SlightlyRound),
            "user v1 outranks system v2"
        );

        let user = TempDir::new("style-sys");
        let system = TempDir::new("style-sys-system");
        system.rung(THEME_DARK_ID, 2, CORNER_RADII_KEY, RADII_ROUND);
        let (value, _) = style_at(Some(&user.0), &system.0);
        assert_eq!(
            value,
            Some(Style::Round),
            "an absent user store falls to system"
        );
    }

    #[test]
    fn a_total_style_miss_names_every_rung() {
        let user = TempDir::new("style-miss");
        let system = TempDir::new("style-miss-system");
        let (value, missed) = style_at(Some(&user.0), &system.0);
        assert_eq!(value, None);
        assert_eq!(
            missed,
            vec![
                format!("user {THEME_DARK_ID}/v2/{CORNER_RADII_KEY}"),
                format!("user {THEME_DARK_ID}/v1/{CORNER_RADII_KEY}"),
                format!("system {THEME_DARK_ID}/v2/{CORNER_RADII_KEY}"),
            ],
            "the one aggregated diagnostic names every rung it tried"
        );
    }

    // --- density read (interface_density) ---------------------------------

    #[test]
    fn density_reads_the_three_store_words() {
        // RON writes the bare enum variant (record §3.3), padded as
        // files are; the UI's "Comfortable" label is not the store's
        // word; Standard is.
        assert_eq!(parse_density("Compact\n"), Some(Density::Compact));
        assert_eq!(parse_density("  Standard\r\n"), Some(Density::Standard));
        assert_eq!(parse_density("\nSpacious \n"), Some(Density::Spacious));
    }

    #[test]
    fn density_garbage_and_case_variants_miss() {
        for text in [
            "",
            "compact", // case variants are not variant names
            "COMFACT",
            "Comfortable", // the UI label, not the store word
            "Compact Standard",
            "Density::Compact",
        ] {
            assert_eq!(
                parse_density(text),
                None,
                "anything but the three words is a miss: {text:?}"
            );
        }
    }

    #[test]
    fn the_density_ladder_reads_user_then_system_and_names_misses() {
        // CosmicTk is a v1 store (record §3.3): two rungs, no middle.
        let user = TempDir::new("density-user");
        let system = TempDir::new("density-user-system");
        user.rung(TK_ID, 1, DENSITY_KEY, "Compact\n");
        system.rung(TK_ID, 1, DENSITY_KEY, "Spacious\n");
        let (value, _) = density_at(Some(&user.0), &system.0);
        assert_eq!(value, Some(Density::Compact), "the user's answer wins");

        let user = TempDir::new("density-sys");
        let system = TempDir::new("density-sys-system");
        system.rung(TK_ID, 1, DENSITY_KEY, "Spacious\n");
        let (value, _) = density_at(Some(&user.0), &system.0);
        assert_eq!(
            value,
            Some(Density::Spacious),
            "absent user falls to system"
        );

        let user = TempDir::new("density-miss");
        let system = TempDir::new("density-miss-system");
        let (value, missed) = density_at(Some(&user.0), &system.0);
        assert_eq!(value, None);
        assert_eq!(
            missed,
            vec![
                format!("user {TK_ID}/v1/{DENSITY_KEY}"),
                format!("system {TK_ID}/v1/{DENSITY_KEY}"),
            ]
        );
    }

    #[test]
    fn ladder_reads_never_create_directories() {
        // cosmic-config's `Config::new` create_dir_all's the user store
        // as a side effect (record §2); Airlock only observes, so a read
        // against absent roots must leave the filesystem untouched.
        let base = TempDir::new("ladder-readonly");
        let user = base.0.join("user-cosmic");
        let system = base.0.join("system-cosmic");
        let (value, missed) = accent_base_at(Some(&user), &system, true);
        assert_eq!(value, None);
        assert_eq!(missed.len(), 3, "three rungs tried, three misses");
        assert!(!user.exists(), "no user store directory was created");
        assert!(!system.exists(), "no system store directory was created");
    }

    // --- interface-font follow ----------------------------------------------

    #[test]
    fn parse_font_family_takes_the_quoted_family_line_only() {
        // The v2 shape cosmic-settings writes (record §3.4): a quoted
        // RON string, other FontConfig fields ignored.
        assert_eq!(
            parse_font_family("FontConfig(\n    family: \"Fira Sans\",\n    weight: Normal,\n)"),
            Some("Fira Sans".to_owned())
        );
        // An unquoted word is not the disk shape ever verified: a
        // miss, never a guess (the record's honest silence).
        assert_eq!(parse_font_family("family: FiraSans"), None);
        assert_eq!(parse_font_family("weight: Normal"), None);
        assert_eq!(parse_font_family("family: \"\""), None);
        assert_eq!(parse_font_family(""), None);
    }

    #[test]
    fn interface_font_prefers_the_installed_vintage_then_the_theme_store() {
        let user = TempDir::new("font-follow");
        let system = TempDir::new("font-follow-system");
        // The installed vintage's user rung wins over the theme store.
        user.rung(TK_ID, 1, INTERFACE_FONT_KEY, "family: \"Fira Sans\"");
        user.rung(THEME_DARK_ID, 2, THEME_FONT_KEY, "family: \"Noto Sans\"");
        let (value, _) = interface_font_at(Some(&user.0), &system.0, true);
        assert_eq!(value.as_deref(), Some("Fira Sans"));

        // Without the Tk file, the theme store's side answers by
        // polarity: per-polarity font stores are as real as the
        // accent's (record §3.4's update_theme sync writes both).
        let user2 = TempDir::new("font-follow-polarity");
        let system2 = TempDir::new("font-follow-polarity-system");
        user2.rung(THEME_DARK_ID, 2, THEME_FONT_KEY, "family: \"Noto Sans\"");
        user2.rung(THEME_LIGHT_ID, 2, THEME_FONT_KEY, "family: \"Inter\"");
        let (dark, _) = interface_font_at(Some(&user2.0), &system2.0, true);
        assert_eq!(dark.as_deref(), Some("Noto Sans"));
        let (light, _) = interface_font_at(Some(&user2.0), &system2.0, false);
        assert_eq!(light.as_deref(), Some("Inter"));

        // Both vintages absent everywhere: the miss, every rung labeled.
        let user3 = TempDir::new("font-follow-miss");
        let system3 = TempDir::new("font-follow-miss-system");
        let (value, missed) = interface_font_at(Some(&user3.0), &system3.0, true);
        assert_eq!(value, None);
        assert_eq!(
            missed.len(),
            5,
            "Tk's two rungs and the theme store's three"
        );
    }

    #[test]
    fn interface_font_floors_to_open_sans_on_a_total_miss() {
        // `interface_font` itself (not the _at core): the floor is the
        // default constant, reached with an empty store tree.
        let family = interface_font(false);
        assert_eq!(family, DEFAULT_INTERFACE_FONT);
    }
}
