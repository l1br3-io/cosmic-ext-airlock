//! The desktop's workspace mode, read from cosmic-comp's own store.
//!
//! COSMIC's "Displays have separate workspaces" gives each monitor its
//! own workspace stack; "Workspaces span displays" mirrors one stack
//! across every monitor. The switcher's window list follows that
//! setting (display-scope, 2026-11-29), and this module is the one
//! read of it.
//!
//! No protocol airlock speaks carries the mode, so it comes from the
//! compositor's own store through the same hand-read ladder the card's
//! theme, style and density already use: cosmic-config's
//! `Config::new("com.system76.CosmicComp", 1)` file for `workspaces`,
//! one RON struct whose `workspace_mode` field holds the variant. Its
//! siblings (`workspace_layout`, `action_on_typing`,
//! `workspace_wraparound`) are ignored, the `r#None` escape included.
//!
//! A missing, unreadable, or unrecognized value is
//! [`WorkspaceMode::OutputBound`], cosmic-comp's own default, so
//! airlock and the compositor cannot disagree about the fallback. Read
//! once per gesture beside the style and density reads: no cache, no
//! key of airlock's own.

use std::path::Path;

use crate::theme;

/// cosmic-comp's config id (its `Config::new` call), the store
/// cosmic-settings writes the same key into.
const STORE_ID: &str = "com.system76.CosmicComp";

/// The store version carrying `workspaces`: v1, as cosmic-comp reads
/// it.
const STORE_VERSION: u32 = 1;

/// The key holding the `WorkspaceConfig` struct.
const WORKSPACES_KEY: &str = "workspaces";

/// How COSMIC arranges workspaces across monitors: cosmic-comp's
/// `WorkspaceMode`. The two variants are the whole domain: anything
/// else in the store is a miss and lands on the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WorkspaceMode {
    /// "Displays have separate workspaces": one independent stack per
    /// monitor. The default, matching cosmic-comp's `#[default]`.
    #[default]
    OutputBound,
    /// "Workspaces span displays": one mirrored stack across every
    /// monitor.
    Global,
}

/// The desktop's workspace mode, or [`WorkspaceMode::OutputBound`] on
/// any miss. No diagnostic: cosmic-comp itself falls back there, so
/// the fallback matches the running desktop.
//
// The open path consumes this at display-scope S3; until then it is the
// `Grouping` precedent: built and pinned, dead in the binary for one task.
// An `allow`, not an `expect`: the tests pin `resolve` instead.
#[allow(dead_code)]
pub fn mode() -> WorkspaceMode {
    resolve(
        theme::user_cosmic_root().as_deref(),
        Path::new(theme::SYSTEM_COSMIC_ROOT),
    )
}

/// The defaulting half of [`mode`]: a total ladder miss is
/// [`WorkspaceMode::OutputBound`].
fn resolve(user_root: Option<&Path>, system_root: &Path) -> WorkspaceMode {
    let (value, _missed) = mode_at(user_root, system_root);
    value.unwrap_or_default()
}

/// The mode answer over explicit store roots: the testable core of
/// [`mode`], shaped like `theme::style_at`. `missed` labels every rung
/// tried on a total miss, for a caller that ever wants a diagnostic;
/// no caller reads it today.
fn mode_at(user_root: Option<&Path>, system_root: &Path) -> (Option<WorkspaceMode>, Vec<String>) {
    theme::ladder_at(
        user_root,
        system_root,
        STORE_ID,
        STORE_VERSION,
        WORKSPACES_KEY,
        parse_mode,
    )
}

/// The mode from one `workspaces` struct's text: the `workspace_mode:`
/// field's variant name, whitespace and comma tolerated. The field is
/// found by name, so the siblings never matter (`r#None` included);
/// any other value is `None`, never a guess and never a panic.
fn parse_mode(text: &str) -> Option<WorkspaceMode> {
    let value = text
        .split_once("workspace_mode:")?
        .1
        .trim_start()
        .chars()
        .take_while(char::is_ascii_alphanumeric)
        .collect::<String>();
    match value.as_str() {
        "OutputBound" => Some(WorkspaceMode::OutputBound),
        "Global" => Some(WorkspaceMode::Global),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// The store's real shape on this host (2026-11-29): the chunk
    /// carries the same text. `r#None` is RON's escape for the name
    /// `None`, and must not confuse the field reader.
    const REAL_STORE: &str = "(
    workspace_mode: OutputBound,
    workspace_layout: Horizontal,
    action_on_typing: r#None,
    workspace_wraparound: true,
)";

    /// The spanning variant of the same struct.
    const REAL_STORE_GLOBAL: &str = "(
    workspace_mode: Global,
    workspace_layout: Vertical,
    action_on_typing: r#None,
    workspace_wraparound: false,
)";

    // --- parse -----------------------------------------------------------

    #[test]
    fn parse_reads_both_variants_from_the_real_struct() {
        assert_eq!(parse_mode(REAL_STORE), Some(WorkspaceMode::OutputBound));
        assert_eq!(parse_mode(REAL_STORE_GLOBAL), Some(WorkspaceMode::Global));
    }

    #[test]
    fn parse_tolerates_whitespace_and_a_missing_trailing_comma() {
        assert_eq!(
            parse_mode("(workspace_mode: Global)"),
            Some(WorkspaceMode::Global)
        );
        assert_eq!(
            parse_mode("\n\tworkspace_mode:Global ,\n"),
            Some(WorkspaceMode::Global)
        );
    }

    #[test]
    fn parse_rejects_anything_but_the_two_variant_names() {
        // A near miss is a miss: the reader never guesses.
        assert_eq!(parse_mode("workspace_mode: Globalish,"), None);
        assert_eq!(parse_mode("workspace_mode: outputbound,"), None);
        assert_eq!(parse_mode("workspace_mode: r#None,"), None);
        // The struct with no field at all.
        assert_eq!(parse_mode("(\n    workspace_layout: Horizontal,\n)"), None);
        assert_eq!(parse_mode(""), None);
    }

    // --- ladder ----------------------------------------------------------

    /// Unique disposable directory (no tempfile dependency), the
    /// `theme::tests` shape.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "airlock-workspace-mode-{tag}-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            ));
            std::fs::create_dir_all(&path).expect("create temp dir");
            TempDir(path)
        }

        /// Writes the `workspaces` key at
        /// `<dir>/com.system76.CosmicComp/v1/workspaces`.
        fn store(&self, body: &str) {
            let dir = self.0.join(STORE_ID).join(format!("v{STORE_VERSION}"));
            std::fs::create_dir_all(&dir).expect("create store dir");
            std::fs::write(dir.join(WORKSPACES_KEY), body).expect("write key");
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn the_user_rung_answers_both_variants() {
        let user = TempDir::new("user-each");
        let system = TempDir::new("user-each-system");
        user.store(REAL_STORE_GLOBAL);
        assert_eq!(resolve(Some(&user.0), &system.0), WorkspaceMode::Global);
        user.store(REAL_STORE);
        assert_eq!(
            resolve(Some(&user.0), &system.0),
            WorkspaceMode::OutputBound
        );
    }

    #[test]
    fn a_missing_user_file_falls_back_to_the_system_rung() {
        let user = TempDir::new("system-rung");
        let system = TempDir::new("system-rung-system");
        system.store(REAL_STORE_GLOBAL);
        assert_eq!(resolve(Some(&user.0), &system.0), WorkspaceMode::Global);
    }

    #[test]
    fn an_unparseable_user_file_does_not_stop_the_ladder() {
        let user = TempDir::new("user-garbage");
        let system = TempDir::new("user-garbage-system");
        user.store("workspace_mode: banana,");
        system.store(REAL_STORE);
        assert_eq!(
            resolve(Some(&user.0), &system.0),
            WorkspaceMode::OutputBound
        );
        // A readable user answer still wins over a garbage system rung.
        user.store(REAL_STORE_GLOBAL);
        system.store("not ron at all");
        assert_eq!(resolve(Some(&user.0), &system.0), WorkspaceMode::Global);
    }

    #[test]
    fn a_total_miss_is_output_bound() {
        let user = TempDir::new("total-miss");
        let system = TempDir::new("total-miss-system");
        // No directory at all.
        assert_eq!(
            resolve(Some(&user.0.join("absent")), &system.0.join("absent")),
            WorkspaceMode::OutputBound
        );
        // An empty struct: readable, no field.
        user.store("(\n)");
        assert_eq!(
            resolve(Some(&user.0), &system.0),
            WorkspaceMode::OutputBound
        );
        // Garbage bytes.
        user.store("(((");
        assert_eq!(
            resolve(Some(&user.0), &system.0),
            WorkspaceMode::OutputBound
        );
        // No user root named by the environment: the system rung only.
        assert_eq!(resolve(None, &system.0), WorkspaceMode::OutputBound);
    }
}
