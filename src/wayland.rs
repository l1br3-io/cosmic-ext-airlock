//! cctk/sctk glue: compositor connection and toplevel/workspace tracking.
//!
//! Protocol objects are translated into the plain types from
//! [`crate::switcher`] at this boundary. [`Session`] is the long-lived
//! connection both flows build on: `airlock list` settles once and renders,
//! while the daemon keeps polling it for live state and sends `activate`
//! requests through the toplevel manager.

use std::collections::{HashMap, HashSet};
use std::thread;
use std::time::{Duration, Instant};

use cosmic_client_toolkit as cctk;
use cctk::cosmic_protocols::toplevel_info::v1::client::zcosmic_toplevel_handle_v1::State as CosmicState;
use cctk::cosmic_protocols::toplevel_info::v1::client::zcosmic_toplevel_handle_v1::ZcosmicToplevelHandleV1;
use cctk::sctk::compositor::{CompositorHandler, CompositorState};
use cctk::sctk::output::{OutputData, OutputHandler, OutputState};
use cctk::sctk::registry::{ProvidesRegistryState, RegistryState};
use cctk::sctk::seat::{
    keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers, RawModifiers},
    pointer::{
        cursor_shape::CursorShapeManager, PointerEvent, PointerEventKind, PointerHandler,
        BTN_LEFT,
    },
    Capability, SeatHandler, SeatState,
};
use cctk::sctk::shell::WaylandSurface;
use cctk::sctk::shell::wlr_layer::{
    Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
    LayerSurfaceConfigure, SurfaceKind,
};
use cctk::sctk::shm::slot::SlotPool;
use cctk::sctk::shm::{Shm, ShmHandler};
use cctk::toplevel_info::{ToplevelInfoHandler, ToplevelInfoState};
use cctk::toplevel_management::{ToplevelManagerHandler, ToplevelManagerState};
use cctk::wayland_client::{Connection, DispatchError, Proxy, QueueHandle, WEnum};
use cctk::wayland_client::backend::WaylandError;
use cctk::wayland_client::globals::registry_queue_init;
use cctk::wayland_client::protocol::wl_output::WlOutput;
use cctk::wayland_client::protocol::wl_surface::WlSurface;
use cctk::wayland_client::protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface};
use cctk::wayland_protocols::ext::foreign_toplevel_list::v1::client::ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1;
use cctk::wayland_protocols::ext::workspace::v1::client::ext_workspace_handle_v1::{ExtWorkspaceHandleV1, State as ExtWorkspaceState};
use cctk::wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::{
    Shape as CursorShape, WpCursorShapeDeviceV1,
};
use cctk::wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::zwp_keyboard_shortcuts_inhibit_manager_v1::{
    self as ksi_manager, ZwpKeyboardShortcutsInhibitManagerV1,
};
use cctk::wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::zwp_keyboard_shortcuts_inhibitor_v1::{
    self as ksi_inhibitor, ZwpKeyboardShortcutsInhibitorV1,
};
use cctk::workspace::{WorkspaceHandler, WorkspaceState};
use wayland_protocols::ext::background_effect::v1::client::ext_background_effect_manager_v1::{
    self as blur_manager, ExtBackgroundEffectManagerV1,
};
use wayland_protocols::ext::background_effect::v1::client::ext_background_effect_surface_v1::{
    self as blur_surface, ExtBackgroundEffectSurfaceV1,
};

use crate::ipc::Direction;
use crate::switcher::{
    Handle, Output, OutputId, Snapshot, Toplevel, WindowScope, Workspace, WorkspaceId,
};
use crate::ui::{self, GestureInput, GestureKey, OverlayModel, PointerInput, RowKind};

/// The release overlay's layer-shell namespace (dev-identity spec,
/// 2026-11-29): byte-stable, pinned by test.
#[cfg(not(feature = "dev-identity"))]
const LAYER_NAMESPACE: &str = "airlock";

/// The dev overlay's namespace: its own surface identity, so compositor
/// tooling can tell a dev card from an installed release's.
#[cfg(feature = "dev-identity")]
const LAYER_NAMESPACE: &str = "airlock-dev";

/// A required protocol the compositor does not offer at a sufficient version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MissingProtocol {
    pub interface: &'static str,
    pub needed_for: &'static str,
}

impl std::fmt::Display for MissingProtocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "missing {}, needed for {}",
            self.interface, self.needed_for
        )
    }
}

impl std::error::Error for MissingProtocol {}

/// Why connecting to (or serving over) the compositor failed.
#[derive(Debug)]
pub enum SessionError {
    Connect(cctk::wayland_client::ConnectError),
    Globals(cctk::wayland_client::globals::GlobalError),
    MissingProtocol(MissingProtocol),
    Dispatch(DispatchError),
    /// The compositor socket died underneath us (for example a compositor
    /// restart).
    Connection(WaylandError),
    NotSettled,
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SessionError::Connect(err) => write!(
                f,
                "cannot connect to a Wayland compositor ({err}); is WAYLAND_DISPLAY set?"
            ),
            SessionError::Globals(err) => write!(f, "compositor registry failed: {err}"),
            SessionError::MissingProtocol(missing) => write!(
                f,
                "compositor is missing a required protocol: {missing}; Airlock targets COSMIC (cosmic-comp)"
            ),
            SessionError::Dispatch(err) => {
                write!(f, "compositor connection failed: {err}")
            }
            SessionError::Connection(err) => {
                write!(f, "lost the compositor connection: {err}")
            }
            SessionError::NotSettled => {
                write!(f, "compositor did not send its initial state in time")
            }
        }
    }
}

impl std::error::Error for SessionError {}

/// Checks that the compositor offers every protocol Airlock needs.
///
/// `toplevel_info_version` is the bound `zcosmic_toplevel_info_v1` version;
/// version 3 carries the workspace membership events Airlock is built on.
pub fn check_protocols(
    has_foreign_toplevel_list: bool,
    toplevel_info_version: Option<u32>,
    has_workspace_manager: bool,
    has_toplevel_manager: bool,
) -> Result<(), MissingProtocol> {
    if !has_foreign_toplevel_list {
        return Err(MissingProtocol {
            interface: "ext_foreign_toplevel_list_v1",
            needed_for: "tracking open windows",
        });
    }
    let version = toplevel_info_version.ok_or(MissingProtocol {
        interface: "zcosmic_toplevel_info_v1",
        needed_for: "window titles, states, and workspace membership",
    })?;
    if version < 3 {
        return Err(MissingProtocol {
            interface: "zcosmic_toplevel_info_v1 version 3",
            needed_for: "window-to-workspace membership",
        });
    }
    if !has_workspace_manager {
        return Err(MissingProtocol {
            interface: "ext_workspace_manager_v1",
            needed_for: "tracking workspaces",
        });
    }
    if !has_toplevel_manager {
        return Err(MissingProtocol {
            interface: "zcosmic_toplevel_manager_v1",
            needed_for: "activating windows",
        });
    }
    Ok(())
}

/// Maps `zcosmic_toplevel_handle_v1` state flags onto the plain [`crate::switcher::State`].
pub fn map_state(states: &HashSet<CosmicState>) -> crate::switcher::State {
    let mut mapped = crate::switcher::State::default();
    for &state in states {
        mapped = mapped.union(match state {
            CosmicState::Maximized => crate::switcher::State::MAXIMIZED,
            CosmicState::Minimized => crate::switcher::State::MINIMIZED,
            CosmicState::Activated => crate::switcher::State::ACTIVATED,
            CosmicState::Fullscreen => crate::switcher::State::FULLSCREEN,
            CosmicState::Sticky => crate::switcher::State::STICKY,
            // Combinations or unknown bits are not meaningful to Airlock.
            _ => continue,
        });
    }
    mapped
}

/// Constants the monitors line prints through: named, so the shape is
/// one place to read.
const UNREPORTED_SIZE: &str = "?x?";
const UNKNOWN_OUTPUT: &str = "?";
const UNNAMED_OUTPUT: &str = "output";

/// What sctk reports as an output's scale before the compositor describes
/// it, and the value every scale read before the snapshot carried monitors
/// fell back to.
const DEFAULT_OUTPUT_SCALE: i32 = 1;

/// `DP-1` for a named monitor, `output 2` for an unnamed one, `?` for
/// an id the snapshot does not carry.
pub fn output_label(outputs: &[Output], id: OutputId) -> String {
    let Some(output) = outputs.iter().find(|output| output.id == id) else {
        return UNKNOWN_OUTPUT.to_owned();
    };
    match &output.name {
        Some(name) => name.clone(),
        None => format!("{UNNAMED_OUTPUT} {}", id.0),
    }
}

/// The monitor the card opened on, and how that was learned: the one the
/// compositor named for the surface (`wl_surface.enter`), else the first
/// monitor in the snapshot, else none at all (the scale floor and the
/// 1080p width then apply). One plain value carries the decision, so the
/// open path, the daemon's frozen session and the log line all read the
/// same answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayChoice {
    /// The compositor named this monitor before anything was drawn.
    Entered(OutputId),
    /// No enter within [`ENTER_WAIT`]: the snapshot's first monitor.
    First(OutputId),
    /// No enter and no monitors: no output has been reported.
    NoOutputs,
}

/// Picks the display from what the wait learned: an entered monitor wins
/// even when the snapshot does not carry it (the surface is on it); the
/// first monitor is the fallback; no monitors is its own answer.
fn choose_display(entered: Option<OutputId>, first: Option<OutputId>) -> DisplayChoice {
    match (entered, first) {
        (Some(entered), _) => DisplayChoice::Entered(entered),
        (None, Some(first)) => DisplayChoice::First(first),
        (None, None) => DisplayChoice::NoOutputs,
    }
}

impl DisplayChoice {
    /// The monitor this choice names, if any: the monitor the card was
    /// placed on, entered or fallback; `None` when no output has been
    /// reported.
    pub fn output(self) -> Option<OutputId> {
        match self {
            Self::Entered(id) | Self::First(id) => Some(id),
            Self::NoOutputs => None,
        }
    }

    /// The one line the open logs: `overlay on DP-1 (enter)`,
    /// `overlay on output 1 (fallback: no enter within 50 ms)`, or
    /// `overlay on unknown monitor (fallback: no outputs)`, each with
    /// the resolved window scope appended: `, windows: this display` or
    /// `, windows: all displays` (display-scope, 2026-11-29). The wait
    /// figure comes from [`ENTER_WAIT`].
    pub fn log_line(&self, outputs: &[Output], scope: WindowScope) -> String {
        let form = match self {
            Self::Entered(id) => format!("overlay on {} (enter)", output_label(outputs, *id)),
            Self::First(id) => format!(
                "overlay on {} (fallback: no enter within {} ms)",
                output_label(outputs, *id),
                ENTER_WAIT.as_millis()
            ),
            Self::NoOutputs => "overlay on unknown monitor (fallback: no outputs)".to_owned(),
        };
        format!("{form}, windows: {}", scope.log_word())
    }
}

/// What the compositor offers the glass card (cosmic-glass, 2026-11-29):
/// the one seam the daemon's resolution consults, so a card is never
/// painted translucent without a blur behind it. Each part is true
/// exactly when its binding is in hand: `blur`, the background-effect
/// manager; `capability`, that manager's blur bit; `corners`, the
/// corner-radius manager. All false is the solid card.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GlassSupport {
    /// The compositor advertises `ext_background_effect_manager_v1`.
    pub blur: bool,
    /// The compositor advertises the corner-radius manager, the one
    /// that shapes a layer surface's blur.
    pub corners: bool,
    /// The background-effect manager answered with the blur bit.
    pub capability: bool,
}

/// The glass support of a session from what it bound and heard: `blur`
/// when the background-effect manager is bound, `corners` when the
/// corner-radius manager is, `capability` when the background-effect
/// manager answered with the blur bit (a bit is only heard through a
/// bound manager).
fn glass_support_from(
    blur_manager: bool,
    blur_capable: bool,
    corner_manager: bool,
) -> GlassSupport {
    GlassSupport {
        blur: blur_manager,
        corners: corner_manager,
        capability: blur_manager && blur_capable,
    }
}

/// One request a glass overlay asks of its compositor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GlassRequest {
    /// `get_background_effect`: the surface's effect object.
    GetEffect,
    /// `set_blur_region` over the whole card, in surface-local pixels.
    Blur { width: u32, height: u32 },
    /// `get_corner_radius_layer`: the surface's corner-radius object.
    GetCorners,
    /// `set_radius`: the card's radius on its four corners, in logical
    /// pixels.
    Radius { corners: [u32; 4] },
    /// `destroy` on the corner-radius object.
    DestroyCorners,
    /// `destroy` on the effect object.
    DestroyEffect,
}

/// The requests a glass overlay has asked its compositor for
/// (cosmic-glass, 2026-11-29), kept apart from the proxies so the
/// sequence is one pure rule. The first update of a frosted card asks
/// for both objects once, for the whole card as its blur region, and for
/// the card's radius on its four corners. An update whose card changed
/// size re-sends the region and the radius; one whose radius alone
/// changed re-sends the radius; any other asks nothing, as does a card
/// that is not frosted. A drop destroys the corner object, then the
/// effect object. Both lengths are the card's own: the region is
/// surface-local and the radius is "given in logical space", so neither
/// scales with the buffer.
#[derive(Debug, Default, PartialEq, Eq)]
struct GlassPlan {
    /// Whether the effect object and the corner-radius object exist.
    created: [bool; 2],
    /// The card whose region was last sent.
    blurred: Option<(u32, u32)>,
    /// The four radii last sent.
    rounded: Option<[u32; 4]>,
}

impl GlassPlan {
    /// The requests one update owes, in order, for a card `width ×
    /// height` logical px whose radius is `radius`.
    fn update(&mut self, frosted: bool, width: u32, height: u32, radius: u32) -> Vec<GlassRequest> {
        if !frosted {
            return Vec::new();
        }
        let mut requests = Vec::new();
        if !self.created[0] {
            self.created[0] = true;
            requests.push(GlassRequest::GetEffect);
        }
        let mut resized = false;
        if self.blurred != Some((width, height)) {
            self.blurred = Some((width, height));
            resized = true;
            requests.push(GlassRequest::Blur { width, height });
        }
        if !self.created[1] {
            self.created[1] = true;
            requests.push(GlassRequest::GetCorners);
        }
        // The layer protocol raises `radius_too_large`, which ends the
        // session, for a value past half its dimension: the card's
        // narrower side bounds the radius before it is sent.
        let corners = [radius.min(width.min(height) / 2); 4];
        if resized || self.rounded != Some(corners) {
            self.rounded = Some(corners);
            requests.push(GlassRequest::Radius { corners });
        }
        requests
    }

    /// The requests a drop owes, in order: nothing for an object never
    /// created.
    fn teardown(&mut self) -> Vec<GlassRequest> {
        let mut requests = Vec::new();
        if self.created[1] {
            self.created[1] = false;
            requests.push(GlassRequest::DestroyCorners);
        }
        if self.created[0] {
            self.created[0] = false;
            requests.push(GlassRequest::DestroyEffect);
        }
        requests
    }
}

/// Whether the manager's `capabilities` event carries the blur bit. The
/// flags arrive as a [`WEnum`]: a value with bits this binding does not
/// know is `Unknown` carrying the raw bits, and the blur bit counts
/// there too, because a newer compositor's extra capability says
/// nothing about whether it blurs.
fn blur_capable(flags: WEnum<blur_manager::Capability>) -> bool {
    let bits = match flags {
        WEnum::Value(capability) => u32::from(capability),
        WEnum::Unknown(raw) => raw,
    };
    bits & u32::from(blur_manager::Capability::Blur) != 0
}

// --- The corner-radius binding, hand-written -------------------------------
//
// The compositor rounds a layer surface's blur to the radius a
// `cosmic_corner_radius_layer_v1` object names. That interface, and the
// manager version that creates it, exist only on cosmic-protocols `main`:
// the published 0.2.0 carries the manager at version 1 and the toplevel
// object alone, and a git dependency is refused (cosmic-glass,
// 2026-11-29). So the binding is written here by hand from the protocol's
// public XML, `unstable/cosmic-corner-radius-unstable-v1.xml`, the way
// wayland-scanner emits one: an `Interface` table and a `Proxy` impl per
// type, on the machinery `wayland-client` already carries in this tree.
// Nothing is added to the tree. The tables carry no C interface: this
// tree runs wayland-backend's Rust backend, which never reads one, where
// the libwayland backend would need the scanner's. The tests quote the
// XML and compare. Only the requests Airlock sends have methods;
// `set_padding` is never sent, because the card's buffer is exactly the
// card.
mod corner_radius {
    use std::os::unix::io::{BorrowedFd, OwnedFd};
    use std::sync::Arc;

    use cctk::sctk::reexports::protocols_wlr::layer_shell::v1::client::__interfaces::ZWLR_LAYER_SURFACE_V1_INTERFACE;
    use cctk::sctk::reexports::protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::ZwlrLayerSurfaceV1;
    use cctk::wayland_client::backend::protocol::{
        AllowNull, Argument, ArgumentType, Interface, Message, MessageDesc, same_interface,
    };
    use cctk::wayland_client::backend::{InvalidId, ObjectData, ObjectId, WeakBackend, smallvec};
    use cctk::wayland_client::{Connection, Dispatch, DispatchError, Proxy, QueueHandle};
    use cctk::wayland_protocols::xdg::shell::client::__interfaces::{
        XDG_SURFACE_INTERFACE, XDG_TOPLEVEL_INTERFACE,
    };
    use cosmic_client_toolkit as cctk;

    /// `cosmic_corner_radius_toplevel_v1`, version 1: the object the
    /// manager's toplevel constructors create. Airlock has no xdg
    /// surfaces and never creates one; the table exists because those
    /// constructors name it.
    pub(super) static CORNER_RADIUS_TOPLEVEL_INTERFACE: Interface = Interface {
        name: "cosmic_corner_radius_toplevel_v1",
        version: 1,
        requests: &[
            MessageDesc {
                name: "destroy",
                signature: &[],
                since: 1,
                is_destructor: true,
                child_interface: None,
                arg_interfaces: &[],
            },
            MessageDesc {
                name: "set_radius",
                signature: &[ArgumentType::Uint; 4],
                since: 1,
                is_destructor: false,
                child_interface: None,
                arg_interfaces: &[],
            },
            MessageDesc {
                name: "unset_radius",
                signature: &[],
                since: 1,
                is_destructor: false,
                child_interface: None,
                arg_interfaces: &[],
            },
        ],
        events: &[],
        c_ptr: None,
    };

    /// `cosmic_corner_radius_layer_v1`, version 1.
    pub(super) static CORNER_RADIUS_LAYER_INTERFACE: Interface = Interface {
        name: "cosmic_corner_radius_layer_v1",
        version: 1,
        requests: &[
            MessageDesc {
                name: "destroy",
                signature: &[],
                since: 1,
                is_destructor: true,
                child_interface: None,
                arg_interfaces: &[],
            },
            MessageDesc {
                name: "set_radius",
                signature: &[ArgumentType::Uint; 4],
                since: 1,
                is_destructor: false,
                child_interface: None,
                arg_interfaces: &[],
            },
            MessageDesc {
                name: "unset_radius",
                signature: &[],
                since: 1,
                is_destructor: false,
                child_interface: None,
                arg_interfaces: &[],
            },
            MessageDesc {
                name: "set_padding",
                signature: &[ArgumentType::Int; 4],
                since: 1,
                is_destructor: false,
                child_interface: None,
                arg_interfaces: &[],
            },
            MessageDesc {
                name: "unset_padding",
                signature: &[],
                since: 1,
                is_destructor: false,
                child_interface: None,
                arg_interfaces: &[],
            },
        ],
        events: &[],
        c_ptr: None,
    };

    /// `cosmic_corner_radius_manager_v1`, version 2: the version that
    /// creates objects for layer surfaces.
    pub(super) static CORNER_RADIUS_MANAGER_INTERFACE: Interface = Interface {
        name: "cosmic_corner_radius_manager_v1",
        version: 2,
        requests: &[
            MessageDesc {
                name: "destroy",
                signature: &[],
                since: 1,
                is_destructor: true,
                child_interface: None,
                arg_interfaces: &[],
            },
            MessageDesc {
                name: "get_corner_radius",
                signature: &[ArgumentType::NewId, ArgumentType::Object(AllowNull::No)],
                since: 1,
                is_destructor: false,
                child_interface: Some(&CORNER_RADIUS_TOPLEVEL_INTERFACE),
                arg_interfaces: &[&XDG_TOPLEVEL_INTERFACE],
            },
            MessageDesc {
                name: "get_corner_radius_surface",
                signature: &[ArgumentType::NewId, ArgumentType::Object(AllowNull::No)],
                since: 2,
                is_destructor: false,
                child_interface: Some(&CORNER_RADIUS_TOPLEVEL_INTERFACE),
                arg_interfaces: &[&XDG_SURFACE_INTERFACE],
            },
            MessageDesc {
                name: "get_corner_radius_layer",
                signature: &[ArgumentType::NewId, ArgumentType::Object(AllowNull::No)],
                since: 2,
                is_destructor: false,
                child_interface: Some(&CORNER_RADIUS_LAYER_INTERFACE),
                arg_interfaces: &[&ZWLR_LAYER_SURFACE_V1_INTERFACE],
            },
        ],
        events: &[],
        c_ptr: None,
    };

    /// The corner-radius manager, `cosmic_corner_radius_manager_v1`.
    #[derive(Clone, Debug)]
    pub(super) struct CosmicCornerRadiusManagerV1 {
        id: ObjectId,
        version: u32,
        data: Option<Arc<dyn ObjectData>>,
        backend: WeakBackend,
    }

    /// What the manager is asked: the one request Airlock sends.
    #[derive(Debug, Clone)]
    pub(super) enum ManagerRequest {
        /// `get_corner_radius_layer` (since 2).
        GetCornerRadiusLayer { layer: ZwlrLayerSurfaceV1 },
    }

    /// The manager has no events.
    #[derive(Debug)]
    pub(super) enum ManagerEvent {}

    impl Proxy for CosmicCornerRadiusManagerV1 {
        type Request<'request> = ManagerRequest;
        type Event = ManagerEvent;

        fn interface() -> &'static Interface {
            &CORNER_RADIUS_MANAGER_INTERFACE
        }

        fn id(&self) -> ObjectId {
            self.id.clone()
        }

        fn version(&self) -> u32 {
            self.version
        }

        fn data<U: Send + Sync + 'static>(&self) -> Option<&U> {
            self.data
                .as_ref()
                .and_then(|arc| arc.data_as_any().downcast_ref::<U>())
        }

        fn object_data(&self) -> Option<&Arc<dyn ObjectData>> {
            self.data.as_ref()
        }

        fn backend(&self) -> &WeakBackend {
            &self.backend
        }

        fn send_request(&self, req: Self::Request<'_>) -> Result<(), InvalidId> {
            let conn = Connection::from_backend(self.backend.upgrade().ok_or(InvalidId)?);
            let id = conn.send_request(self, req, None)?;
            debug_assert!(id.is_null());
            Ok(())
        }

        fn send_constructor<I: Proxy>(
            &self,
            req: Self::Request<'_>,
            data: Arc<dyn ObjectData>,
        ) -> Result<I, InvalidId> {
            let conn = Connection::from_backend(self.backend.upgrade().ok_or(InvalidId)?);
            let id = conn.send_request(self, req, Some(data))?;
            Proxy::from_id(&conn, id)
        }

        fn from_id(conn: &Connection, id: ObjectId) -> Result<Self, InvalidId> {
            if !same_interface(id.interface(), Self::interface()) && !id.is_null() {
                return Err(InvalidId);
            }
            let version = conn
                .object_info(id.clone())
                .map(|info| info.version)
                .unwrap_or(0);
            let data = conn.get_object_data(id.clone()).ok();
            let backend = conn.backend().downgrade();
            Ok(Self {
                id,
                data,
                version,
                backend,
            })
        }

        fn inert(backend: WeakBackend) -> Self {
            Self {
                id: ObjectId::null(),
                data: None,
                version: 0,
                backend,
            }
        }

        fn parse_event(
            _conn: &Connection,
            msg: Message<ObjectId, OwnedFd>,
        ) -> Result<(Self, Self::Event), DispatchError> {
            Err(DispatchError::BadMessage {
                sender_id: msg.sender_id,
                interface: Self::interface().name,
                opcode: msg.opcode,
            })
        }

        fn write_request<'a>(
            &self,
            conn: &Connection,
            msg: Self::Request<'a>,
        ) -> Result<
            (
                Message<ObjectId, BorrowedFd<'a>>,
                Option<(&'static Interface, u32)>,
            ),
            InvalidId,
        > {
            match msg {
                ManagerRequest::GetCornerRadiusLayer { layer } => {
                    let my_info = conn.object_info(self.id())?;
                    let child = Some((CosmicCornerRadiusLayerV1::interface(), my_info.version));
                    let args = smallvec::SmallVec::from_vec(vec![
                        Argument::NewId(ObjectId::null()),
                        Argument::Object(Proxy::id(&layer)),
                    ]);
                    Ok((
                        Message {
                            sender_id: self.id.clone(),
                            opcode: 3,
                            args,
                        },
                        child,
                    ))
                }
            }
        }
    }

    impl CosmicCornerRadiusManagerV1 {
        /// `get_corner_radius_layer` (since 2): the layer surface's
        /// corner-radius object.
        pub(super) fn get_corner_radius_layer<
            U: Send + Sync + 'static,
            D: Dispatch<CosmicCornerRadiusLayerV1, U> + 'static,
        >(
            &self,
            layer: &ZwlrLayerSurfaceV1,
            qh: &QueueHandle<D>,
            udata: U,
        ) -> CosmicCornerRadiusLayerV1 {
            self.send_constructor(
                ManagerRequest::GetCornerRadiusLayer {
                    layer: layer.clone(),
                },
                qh.make_data::<CosmicCornerRadiusLayerV1, U>(udata),
            )
            .unwrap_or_else(|_| Proxy::inert(self.backend.clone()))
        }
    }

    /// A layer surface's corner-radius object,
    /// `cosmic_corner_radius_layer_v1`.
    #[derive(Clone, Debug)]
    pub(super) struct CosmicCornerRadiusLayerV1 {
        id: ObjectId,
        version: u32,
        data: Option<Arc<dyn ObjectData>>,
        backend: WeakBackend,
    }

    /// What the corner-radius object is asked: the two requests Airlock
    /// sends.
    #[derive(Debug, Clone)]
    pub(super) enum LayerRequest {
        /// `destroy`.
        Destroy,
        /// `set_radius`: the four corners, in logical pixels.
        SetRadius {
            top_left: u32,
            top_right: u32,
            bottom_right: u32,
            bottom_left: u32,
        },
    }

    /// The corner-radius object has no events.
    #[derive(Debug)]
    pub(super) enum LayerEvent {}

    impl Proxy for CosmicCornerRadiusLayerV1 {
        type Request<'request> = LayerRequest;
        type Event = LayerEvent;

        fn interface() -> &'static Interface {
            &CORNER_RADIUS_LAYER_INTERFACE
        }

        fn id(&self) -> ObjectId {
            self.id.clone()
        }

        fn version(&self) -> u32 {
            self.version
        }

        fn data<U: Send + Sync + 'static>(&self) -> Option<&U> {
            self.data
                .as_ref()
                .and_then(|arc| arc.data_as_any().downcast_ref::<U>())
        }

        fn object_data(&self) -> Option<&Arc<dyn ObjectData>> {
            self.data.as_ref()
        }

        fn backend(&self) -> &WeakBackend {
            &self.backend
        }

        fn send_request(&self, req: Self::Request<'_>) -> Result<(), InvalidId> {
            let conn = Connection::from_backend(self.backend.upgrade().ok_or(InvalidId)?);
            let id = conn.send_request(self, req, None)?;
            debug_assert!(id.is_null());
            Ok(())
        }

        fn send_constructor<I: Proxy>(
            &self,
            _req: Self::Request<'_>,
            _data: Arc<dyn ObjectData>,
        ) -> Result<I, InvalidId> {
            Err(InvalidId)
        }

        fn from_id(conn: &Connection, id: ObjectId) -> Result<Self, InvalidId> {
            if !same_interface(id.interface(), Self::interface()) && !id.is_null() {
                return Err(InvalidId);
            }
            let version = conn
                .object_info(id.clone())
                .map(|info| info.version)
                .unwrap_or(0);
            let data = conn.get_object_data(id.clone()).ok();
            let backend = conn.backend().downgrade();
            Ok(Self {
                id,
                data,
                version,
                backend,
            })
        }

        fn inert(backend: WeakBackend) -> Self {
            Self {
                id: ObjectId::null(),
                data: None,
                version: 0,
                backend,
            }
        }

        fn parse_event(
            _conn: &Connection,
            msg: Message<ObjectId, OwnedFd>,
        ) -> Result<(Self, Self::Event), DispatchError> {
            Err(DispatchError::BadMessage {
                sender_id: msg.sender_id,
                interface: Self::interface().name,
                opcode: msg.opcode,
            })
        }

        fn write_request<'a>(
            &self,
            _conn: &Connection,
            msg: Self::Request<'a>,
        ) -> Result<
            (
                Message<ObjectId, BorrowedFd<'a>>,
                Option<(&'static Interface, u32)>,
            ),
            InvalidId,
        > {
            let (opcode, args) = match msg {
                LayerRequest::Destroy => (0, smallvec::SmallVec::new()),
                LayerRequest::SetRadius {
                    top_left,
                    top_right,
                    bottom_right,
                    bottom_left,
                } => (
                    1,
                    smallvec::SmallVec::from_vec(vec![
                        Argument::Uint(top_left),
                        Argument::Uint(top_right),
                        Argument::Uint(bottom_right),
                        Argument::Uint(bottom_left),
                    ]),
                ),
            };
            Ok((
                Message {
                    sender_id: self.id.clone(),
                    opcode,
                    args,
                },
                None,
            ))
        }
    }

    impl CosmicCornerRadiusLayerV1 {
        /// `destroy`, a destructor: the corner radius is unset on the next
        /// commit.
        pub(super) fn destroy(&self) {
            let _ = self.send_request(LayerRequest::Destroy);
        }

        /// `set_radius`: the card's radius on its four corners, in
        /// logical pixels, the units the protocol names.
        pub(super) fn set_radius(
            &self,
            top_left: u32,
            top_right: u32,
            bottom_right: u32,
            bottom_left: u32,
        ) {
            let _ = self.send_request(LayerRequest::SetRadius {
                top_left,
                top_right,
                bottom_right,
                bottom_left,
            });
        }
    }
}

/// The render scale for a reported output scale: `max(2, scale)`, so
/// HiDPI outputs get native pixels instead of an upscaled blur, and a
/// compositor's placeholder scale of 1 never draws below the floor.
fn render_scale_from(output_scale: i32) -> u32 {
    u32::try_from(output_scale)
        .unwrap_or(1)
        .max(RENDER_SCALE_FLOOR)
}

/// The logical width a monitor reported, when it is usable for sizing:
/// positive and representable. `None` leaves the caller on its own
/// fallback.
fn logical_width_from(logical_size: Option<(i32, i32)>) -> Option<u32> {
    logical_size.and_then(|(width, _)| u32::try_from(width).ok().filter(|width| *width > 0))
}

/// The labels of `ids` in id order: the stable order every monitor list
/// prints in, whatever order the compositor reported.
fn output_labels(outputs: &[Output], ids: &HashSet<OutputId>) -> Vec<String> {
    let mut ids: Vec<OutputId> = ids.iter().copied().collect();
    ids.sort_unstable();
    ids.iter().map(|id| output_label(outputs, *id)).collect()
}

/// The ` on <label>` suffix a workspace line carries: every monitor the
/// workspace is on, joined with `+`, or nothing when it is on no known
/// monitor.
fn workspace_outputs_suffix(outputs: &[Output], ids: &HashSet<OutputId>) -> String {
    let labels = output_labels(outputs, ids);
    if labels.is_empty() {
        return String::new();
    }
    format!(" on {}", labels.join("+"))
}

/// The ` outputs (<label>, ...)` suffix a toplevel line carries: every
/// monitor the window is on, or nothing when the compositor attributes
/// none.
fn toplevel_outputs_suffix(outputs: &[Output], ids: &HashSet<OutputId>) -> String {
    let labels = output_labels(outputs, ids);
    if labels.is_empty() {
        return String::new();
    }
    format!(" outputs ({})", labels.join(", "))
}

/// The toolkit's facts about one monitor, trimmed to what a snapshot
/// carries. Built at the translation boundary only.
struct OutputFacts {
    name: Option<String>,
    logical_size: Option<(i32, i32)>,
    scale: i32,
}

/// One monitor as plain data. An undescribed monitor (`facts` is `None`:
/// the compositor has not sent `info()` yet) keeps its id and takes the
/// toolkit's defaults, no name and no logical size at scale 1.
fn plain_output(id: OutputId, facts: Option<OutputFacts>) -> Output {
    let Some(facts) = facts else {
        return Output {
            id,
            scale: DEFAULT_OUTPUT_SCALE,
            ..Output::default()
        };
    };
    Output {
        id,
        name: facts.name,
        logical_size: facts.logical_size,
        scale: facts.scale,
    }
}

/// Renders a snapshot as the stable, human-readable `airlock list` output.
/// Workspaces are listed sorted by coordinates, toplevels by handle.
pub fn format_snapshot(snapshot: &Snapshot) -> String {
    let mut workspaces = snapshot.workspaces.clone();
    workspaces.sort_by(|a, b| {
        a.coordinates
            .cmp(&b.coordinates)
            .then_with(|| a.id.cmp(&b.id))
    });
    let mut toplevels = snapshot.toplevels.clone();
    toplevels.sort_by_key(|toplevel| toplevel.handle);

    let mut out = String::new();
    match snapshot.visible.as_slice() {
        [] => out.push_str("active workspace: none\n"),
        [only] => {
            let workspace = workspaces.iter().find(|workspace| workspace.id == *only);
            let name = workspace
                .map(|workspace| workspace.name.as_str())
                .unwrap_or("?");
            let suffix = workspace
                .map(|workspace| workspace_outputs_suffix(&snapshot.outputs, &workspace.outputs))
                .unwrap_or_default();
            out.push_str(&format!("active workspace: {} ({name}){suffix}\n", only.0));
        }
        // One workspace per output: name them all, so a multi-monitor
        // listing can be read against the windows' workspace sets.
        visible => {
            out.push_str("active workspaces: ");
            for (index, id) in visible.iter().enumerate() {
                let workspace = workspaces.iter().find(|workspace| workspace.id == *id);
                let name = workspace
                    .map(|workspace| workspace.name.as_str())
                    .unwrap_or("?");
                let suffix = workspace
                    .map(|workspace| {
                        workspace_outputs_suffix(&snapshot.outputs, &workspace.outputs)
                    })
                    .unwrap_or_default();
                if index > 0 {
                    out.push_str(", ");
                }
                out.push_str(&format!("{} ({name}){suffix}", id.0));
            }
            out.push('\n');
        }
    }
    // Every monitor once, in toolkit bind order: the same order the
    // snapshot's `outputs` carries, so a listing can be read against the
    // monitor sets below.
    if snapshot.outputs.is_empty() {
        out.push_str("outputs: none\n");
    } else {
        let monitors = snapshot
            .outputs
            .iter()
            .map(|output| {
                let size = output
                    .logical_size
                    .map(|(width, height)| format!("{width}x{height}"))
                    .unwrap_or_else(|| UNREPORTED_SIZE.to_owned());
                format!(
                    "{} {} {} scale {}",
                    output.id.0,
                    output_label(&snapshot.outputs, output.id),
                    size,
                    output.scale
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        out.push_str(&format!("outputs: {monitors}\n"));
    }
    for workspace in &workspaces {
        out.push_str(&format!(
            "workspace {}: {}{}\n",
            workspace.id.0,
            workspace.name,
            workspace_outputs_suffix(&snapshot.outputs, &workspace.outputs),
        ));
    }
    for toplevel in &toplevels {
        let mut ids: Vec<u64> = toplevel.workspaces.iter().map(|id| id.0).collect();
        ids.sort_unstable();
        let ids = ids
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        out.push_str(&format!(
            "toplevel {}: \"{}\" app_id \"{}\" state ({}) workspaces ({}){}\n",
            toplevel.handle.0,
            toplevel.title,
            toplevel.app_id,
            state_names(toplevel.state).join(", "),
            ids,
            toplevel_outputs_suffix(&snapshot.outputs, &toplevel.outputs),
        ));
    }
    out
}

/// Flag names in wire order for stable `list` output.
fn state_names(state: crate::switcher::State) -> Vec<&'static str> {
    let mut names = Vec::new();
    for (flag, name) in [
        (crate::switcher::State::MAXIMIZED, "maximized"),
        (crate::switcher::State::MINIMIZED, "minimized"),
        (crate::switcher::State::ACTIVATED, "activated"),
        (crate::switcher::State::FULLSCREEN, "fullscreen"),
        (crate::switcher::State::STICKY, "sticky"),
    ] {
        if state.contains(flag) {
            names.push(name);
        }
    }
    names
}

/// Assigns a protocol handle its stable plain id: first-seen order, the
/// same id for a handle seen before, and a dead handle's id is never
/// handed out again because the counter only moves forward.
fn stable_id<H, I>(
    ids: &mut HashMap<H, I>,
    next: &mut u64,
    handle: &H,
    id: impl FnOnce(u64) -> I,
) -> I
where
    H: Clone + Eq + std::hash::Hash,
    I: Copy,
{
    if let Some(id) = ids.get(handle) {
        return *id;
    }
    *next += 1;
    let assigned = id(*next);
    ids.insert(handle.clone(), assigned);
    assigned
}

/// Event-loop state for the compositor connection, shared by the one-shot
/// `airlock list` flow and the daemon's serve loop.
pub(crate) struct App {
    registry_state: RegistryState,
    output_state: OutputState,
    toplevel_info_state: ToplevelInfoState,
    toplevel_manager_state: ToplevelManagerState,
    workspace_state: WorkspaceState,
    seat_state: SeatState,
    compositor: CompositorState,
    layer_shell: LayerShell,
    shm: Shm,
    shortcuts_inhibit: ZwpKeyboardShortcutsInhibitManagerV1,
    /// First seat seen; hands activation requests. Tracked by [`SeatHandler`]
    /// because the seat is also what binds the overlay keyboard.
    seat: Option<wl_seat::WlSeat>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<wl_pointer::WlPointer>,
    /// The cursor-shape manager (`wp_cursor_shape_v1`), when the
    /// compositor offers it: an optional protocol, so a compositor
    /// without it keeps whatever cursor it was showing (`None`, no
    /// request, no failure).
    cursor_shapes: Option<CursorShapeManager>,
    /// The bound pointer's cursor-shape device, created with the pointer
    /// (`SeatHandler::new_capability`) so the overlay can set its hand
    /// cursor on entry.
    shape_device: Option<WpCursorShapeDeviceV1>,
    /// The background-effect manager (`ext_background_effect_manager_v1`),
    /// when the compositor offers it: an optional protocol like the
    /// cursor-shape manager (cosmic-glass, 2026-11-29). `None` carries
    /// "no blur protocol": no request is ever sent, the session never
    /// fails, and the daemon keeps the card solid.
    blur_manager: Option<ExtBackgroundEffectManagerV1>,
    /// Whether the manager answered with the blur capability, cached
    /// from its `capabilities` event: a compositor can offer the protocol
    /// and still be unable to blur.
    blur_capable: bool,
    /// The corner-radius manager (`cosmic_corner_radius_manager_v1` at
    /// version 2), when the compositor offers that version: optional
    /// like the blur manager. `None` carries "no corner protocol": the
    /// binding is [`corner_radius`], and without it the card is solid.
    corner_manager: Option<corner_radius::CosmicCornerRadiusManagerV1>,
    /// Last shift state the seat reported, for classifying Tab presses.
    shift_held: bool,
    /// Last Ctrl state the seat reported, for classifying digit presses.
    ctrl_held: bool,
    /// Last Alt state the seat reported, for classifying W presses:
    /// Alt+W is the grouped mode's → twin, so the letter only counts
    /// while the gesture's own modifier is held.
    alt_held: bool,
    overlay: Option<Overlay>,
    /// The daemon's text system, installed right after connect (one
    /// font scan at startup, OQ 1; `airlock list` never pays it: the
    /// connection starts [`TextSystem::empty`], which is also the
    /// zero-fonts floor's marker).
    text: crate::text::TextSystem,
    /// Gesture inputs queued by keyboard handlers during dispatch; the
    /// daemon's serve loop drains them after each poll.
    gesture_inputs: Vec<GestureInput>,
    /// Pointer inputs queued by the pointer handler during dispatch;
    /// drained beside the gesture inputs.
    pointer_inputs: Vec<PointerInput>,
    /// The scroll bar drag's carry while the left button is held on the
    /// bar (list-scroll, 2026-11-29): the pointer's logical distance from
    /// the grabbed thumb's top, captured at the press so the thumb never
    /// jumps under the cursor. `None` while no drag stands; a release, a
    /// leave, or a lost card forgets it.
    drag: Option<f64>,
    /// Sub-notch wheel position in `value120` units, carried across
    /// pointer frames so a notch split over several deltas still steps
    /// exactly once (see [`ui::wheel_notches`]).
    wheel_residual: i32,
    /// The last accepted wheel notch's direction and axis-event time, so
    /// a machine-made echo of it (same direction within
    /// [`ui::ECHO_WINDOW_MS`], as virtualized mouse relays deliver) can
    /// be dropped instead of double-stepping (see [`ui::notch_is_echo`]).
    last_notch: Option<(Direction, u32)>,
    /// Identity maps so plain ids stay stable across snapshots for the
    /// daemon's lifetime; first-seen order assigns them.
    workspace_ids: HashMap<ExtWorkspaceHandleV1, WorkspaceId>,
    next_workspace_id: u64,
    toplevel_ids: HashMap<ExtForeignToplevelHandleV1, Handle>,
    next_toplevel_id: u64,
    output_ids: HashMap<wl_output::WlOutput, OutputId>,
    next_output_id: u64,
    info_done: bool,
    workspace_done: bool,
}

impl App {
    fn workspace_id(&mut self, handle: &ExtWorkspaceHandleV1) -> WorkspaceId {
        stable_id(
            &mut self.workspace_ids,
            &mut self.next_workspace_id,
            handle,
            WorkspaceId,
        )
    }

    fn toplevel_id(&mut self, handle: &ExtForeignToplevelHandleV1) -> Handle {
        stable_id(
            &mut self.toplevel_ids,
            &mut self.next_toplevel_id,
            handle,
            Handle,
        )
    }

    fn output_id(&mut self, output: &wl_output::WlOutput) -> OutputId {
        stable_id(
            &mut self.output_ids,
            &mut self.next_output_id,
            output,
            OutputId,
        )
    }
}

impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }

    cctk::sctk::registry_handlers!(OutputState, SeatState);
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    // Monitors are read from `OutputState` where they are needed: the
    // first monitor is `outputs().next()`, one source with the
    // snapshot's `outputs` list.
    fn new_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }

    fn update_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }

    fn output_destroyed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }
}

impl ToplevelInfoHandler for App {
    fn toplevel_info_state(&mut self) -> &mut ToplevelInfoState {
        &mut self.toplevel_info_state
    }

    fn new_toplevel(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _toplevel: &ExtForeignToplevelHandleV1,
    ) {
    }

    fn update_toplevel(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _toplevel: &ExtForeignToplevelHandleV1,
    ) {
    }

    fn toplevel_closed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        toplevel: &ExtForeignToplevelHandleV1,
    ) {
        // Forget the id so a recycled object never inherits a closed
        // window's identity.
        self.toplevel_ids.remove(toplevel);
    }

    fn info_done(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>) {
        self.info_done = true;
    }
}

impl WorkspaceHandler for App {
    fn workspace_state(&mut self) -> &mut WorkspaceState {
        &mut self.workspace_state
    }

    fn done(&mut self) {
        self.workspace_done = true;
    }
}

impl ToplevelManagerHandler for App {
    fn toplevel_manager_state(&mut self) -> &mut ToplevelManagerState {
        &mut self.toplevel_manager_state
    }

    fn capabilities(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _capabilities: Vec<
            WEnum<
                cctk::cosmic_protocols::toplevel_management::v1::client::zcosmic_toplevel_manager_v1::ZcosmicToplelevelManagementCapabilitiesV1,
            >,
        >,
    ) {
    }
}

impl SeatHandler for App {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }

    fn new_seat(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, seat: wl_seat::WlSeat) {
        if self.seat.is_none() {
            eprintln!("airlock daemon: seat arrived");
            self.seat = Some(seat);
        }
    }

    fn new_capability(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard {
            // Pre-existing seats never trigger new_seat (the initial
            // registry burst is consumed before handlers exist), so the
            // seat is captured here, from its capability event.
            if self.seat.is_none() {
                eprintln!("airlock daemon: seat arrived (with keyboard)");
                self.seat = Some(seat.clone());
            }
            if self.keyboard.is_none() {
                eprintln!("airlock daemon: seat keyboard bound");
                self.keyboard = self.seat_state.get_keyboard(qh, &seat, None).ok();
            }
        }
        if capability == Capability::Pointer && self.pointer.is_none() {
            eprintln!("airlock daemon: seat pointer bound");
            self.pointer = self.seat_state.get_pointer(qh, &seat).ok();
            // The shape device rides the same pointer (`pointer-cursor`):
            // one per wl_pointer, taken from the manager when the
            // compositor offers the protocol at all.
            if let (Some(manager), Some(pointer)) = (&self.cursor_shapes, &self.pointer) {
                self.shape_device = Some(manager.get_shape_device(pointer, qh));
            }
        }
    }

    fn remove_capability(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard
            && let Some(keyboard) = self.keyboard.take()
        {
            keyboard.release();
        }
        if capability == Capability::Pointer
            && let Some(pointer) = self.pointer.take()
        {
            pointer.release();
            if let Some(device) = self.shape_device.take() {
                device.destroy();
            }
        }
    }

    fn remove_seat(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, seat: wl_seat::WlSeat) {
        if self.seat.as_ref() == Some(&seat) {
            self.seat = None;
        }
    }
}

// The overlay gesture: key presses and modifier reports are normalized into
// gesture inputs here; the daemon's serve loop drains them and applies the
// outputs. Focus loss is queued the same way so every path that can close
// the overlay flows through one state machine.
impl KeyboardHandler for App {
    fn enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _surface: &wl_surface::WlSurface,
        _serial: u32,
        _raw: &[u32],
        _keysyms: &[Keysym],
    ) {
    }

    fn leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        surface: &wl_surface::WlSurface,
        _serial: u32,
    ) {
        let losing_focus = self
            .overlay
            .as_ref()
            .is_some_and(|overlay| overlay.wl_surface() == surface);
        if losing_focus {
            self.gesture_inputs.push(GestureInput::FocusLost);
        }
    }

    fn press_key(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        event: KeyEvent,
    ) {
        // The key map rides the shown card: the overlay carries the mode
        // it was painted under, so every key means what the visible list
        // shows. An overlay that has not taken its first update yet
        // interprets nothing: no list is visible to address. Modifier
        // reports and focus loss still queue below, so an Alt release in
        // that window still commits the gesture.
        let Some(mode) = self
            .overlay
            .as_ref()
            .and_then(|overlay| overlay.card())
            .map(|card| card.mode)
        else {
            return;
        };
        let input = ui::key_input(
            event.keysym,
            self.shift_held,
            self.ctrl_held,
            self.alt_held,
            mode,
        );
        // The Select twins: `key_input` stays pure (a keysym →
        // address translation), and every address resolves to its
        // window here, at event receipt against the live model:
        // the keyboard twin of the pointer boundary's capture. A
        // row (flat Ctrl+N), a level-1 entry (vertical grouped
        // Ctrl+N), or the Nth content tile in reading order
        // (combined Ctrl+N: the card's rows interleave band 1's
        // `…`, so the ordinal skips affordances exactly as the
        // hints do); everything else queues unchanged.
        let input = match input {
            GestureInput::Press {
                key: GestureKey::Select(row),
                shift,
            } => GestureInput::Press {
                key: GestureKey::SelectHandle(match mode {
                    ui::KeyMode::GroupedHorizontal => self
                        .overlay
                        .as_ref()
                        .and_then(|overlay| overlay.card())
                        .and_then(|card| card.model.content_tile_handle(row)),
                    _ => self.overlay_row_handle(row),
                }),
                shift,
            },
            GestureInput::Press {
                key: GestureKey::SelectApp(n),
                shift,
            } => GestureInput::Press {
                key: GestureKey::SelectHandle(self.overlay_app_handle(n)),
                shift,
            },
            other => other,
        };
        self.gesture_inputs.push(input);
    }

    fn release_key(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        _event: KeyEvent,
    ) {
    }

    fn repeat_key(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        _event: KeyEvent,
    ) {
    }

    fn update_modifiers(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        modifiers: Modifiers,
        _raw_modifiers: RawModifiers,
        _layout: u32,
    ) {
        self.shift_held = modifiers.shift;
        self.ctrl_held = modifiers.ctrl;
        self.alt_held = modifiers.alt;
        if self.overlay.is_some() {
            self.gesture_inputs
                .push(GestureInput::Modifiers { alt: modifiers.alt });
        }
    }
}

// The pointer vocabulary of the same gesture: wl_pointer events on the
// overlay surface normalize into pointer inputs here; the daemon's serve
// loop drains them and applies the outputs, exactly as keysyms do via
// `key_input`. Events on other surfaces, and every event while no
// overlay is mapped, are dropped.
impl PointerHandler for App {
    fn pointer_frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _pointer: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for event in events {
            if !self
                .overlay
                .as_ref()
                .is_some_and(|overlay| *overlay.wl_surface() == event.surface)
            {
                continue;
            }
            match event.kind {
                // The pointing hand on entry (`pointer-cursor`): every
                // pixel of the card is a click target (rows and tiles
                // activate, the × closes), so the hand tells the truth
                // from the moment the pointer crosses in, set with the
                // enter's own serial as the shape protocol intends. A
                // compositor without the protocol keeps its cursor.
                PointerEventKind::Enter { serial } => {
                    if let Some(device) = &self.shape_device {
                        device.set_shape(serial, CursorShape::Pointer);
                    }
                    let (row, handle) = self.overlay_row_handle_at(event.position);
                    self.pointer_inputs
                        .push(PointerInput::Hover { row, handle });
                }
                PointerEventKind::Motion { .. } => {
                    // A held bar drag owns the motion (list-scroll,
                    // 2026-11-29): the pointer carries the thumb, the
                    // live model maps its top onto a whole window, and no
                    // hover runs underneath (a crossing would move the
                    // selection, and that ends the roll). A drag whose
                    // bar is gone (the card left) is forgotten and the
                    // motion reads as a hover again.
                    if let Some(grab) = self.drag {
                        match self.overlay_scroll_start_at(event.position, grab) {
                            Some(start) => {
                                self.pointer_inputs.push(PointerInput::Scroll { start });
                                if let Some(overlay) = self.overlay.as_mut() {
                                    overlay.touch();
                                }
                            }
                            None => {
                                self.drag = None;
                                let (row, handle) = self.overlay_row_handle_at(event.position);
                                self.pointer_inputs
                                    .push(PointerInput::Hover { row, handle });
                            }
                        }
                    } else {
                        let (row, handle) = self.overlay_row_handle_at(event.position);
                        self.pointer_inputs
                            .push(PointerInput::Hover { row, handle });
                    }
                }
                // A leave forgets the row without selecting: the next
                // entry into a row is a crossing again, so returning to
                // the row the pointer just left re-asserts intent. A held
                // drag cannot outlive the pointer leaving the card: its
                // carry goes with the row.
                PointerEventKind::Leave { .. } => {
                    self.drag = None;
                    self.pointer_inputs.push(PointerInput::Hover {
                        row: None,
                        handle: None,
                    });
                }
                // A press carries the seat's last-known position, so the
                // click lands where the cursor is, addressing the handle
                // captured at the press. The bar's grab comes first
                // (list-scroll, 2026-11-29): a press inside the thumb's
                // zone begins a drag and is never a click or a close.
                // Then the `close-window` split: a press inside a
                // row's × zone closes that row's windows (an app row's
                // whole app). Then the disclosure split: a press on a
                // parent row's caret toggles its group and never
                // activates. Any other press on a content row
                // activates. Non-left buttons, presses not on any row,
                // and presses on continuation rows (no handle) mean
                // nothing to the switcher.
                PointerEventKind::Press { button, .. } if button == BTN_LEFT => {
                    if let Some(grab) = self.overlay_scrollbar_grab_at(event.position) {
                        self.drag = Some(grab);
                        self.pointer_inputs.push(PointerInput::DragStart);
                        if let Some(overlay) = self.overlay.as_mut() {
                            overlay.touch();
                        }
                    } else if let Some((handle, app)) = self.overlay_close_target_at(event.position)
                    {
                        self.pointer_inputs
                            .push(PointerInput::Close { handle, app });
                    } else if let Some(row) = self.overlay_caret_target_at(event.position) {
                        // The disclosure caret (disclosure, 2026-11-30):
                        // a parent row's own glyph toggles its group;
                        // every other press on the row still activates.
                        self.pointer_inputs.push(PointerInput::Disclose { row });
                    } else if let (_, Some(handle)) = self.overlay_row_handle_at(event.position) {
                        self.pointer_inputs.push(PointerInput::Click { handle });
                    }
                }
                // The release ends a bar drag (list-scroll, 2026-11-29):
                // the session keeps the selection and window the drag
                // left, and the carry is forgotten so the next press
                // starts fresh.
                PointerEventKind::Release { button, .. } if button == BTN_LEFT => {
                    if self.drag.take().is_some() {
                        self.pointer_inputs.push(PointerInput::DragEnd);
                        if let Some(overlay) = self.overlay.as_mut() {
                            overlay.touch();
                        }
                    }
                }
                PointerEventKind::Axis { time, vertical, .. } => {
                    // One input per whole notch, the vertical axis
                    // only. v120 first, its sub-notch remainder carried
                    // into the next event so a notch split across deltas
                    // (60+60, a touchpad's stream) steps exactly once;
                    // the legacy discrete step applies only when the
                    // compositor sends no v120 and is whole notches
                    // already. A whole notch that only echoes the last
                    // accepted one (same direction inside the echo
                    // window, as virtualized mouse relays deliver a
                    // detent twice) steps nothing: it is machine-made,
                    // not a second detent.
                    let (notches, residual) = ui::wheel_notches(
                        vertical.value120,
                        vertical.discrete,
                        self.wheel_residual,
                    );
                    self.wheel_residual = residual;
                    if notches != 0 {
                        let direction = if notches > 0 {
                            Direction::Next
                        } else {
                            Direction::Previous
                        };
                        if !ui::notch_is_echo(direction, time, self.last_notch) {
                            self.last_notch = Some((direction, time));
                            // The echo rule read, a click's meaning is the
                            // live card's (list-scroll revision,
                            // 2026-11-30): a tall card that truncates
                            // rolls by the event's whole notches, a tall
                            // card that fits has nothing to roll, and the
                            // strip steps once per click as before.
                            if self.overlay_rolls() {
                                self.pointer_inputs.push(PointerInput::Roll {
                                    rows: notches as isize * ui::WHEEL_ROWS_PER_NOTCH,
                                });
                            } else {
                                for _ in 0..notches.unsigned_abs() {
                                    self.pointer_inputs.push(PointerInput::Wheel(direction));
                                }
                            }
                        }
                    }
                }
                // Releases of other buttons, non-left presses, and axis
                // stops carry no switcher meaning.
                _ => {}
            }
        }
    }
}

impl CompositorHandler for App {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_factor: i32,
    ) {
    }

    fn transform_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_transform: wl_output::Transform,
    ) {
    }

    // Airlock draws on state changes, never on frame callbacks.
    fn frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _time: u32,
    ) {
    }

    // The compositor names the monitor it placed the overlay's surface
    // on (display-placement, 2026-11-29): the one fact the open path
    // waits for before it draws, since scale and width resolve from that
    // monitor. Only the overlay's own surface is recorded.
    fn surface_enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        output: &wl_output::WlOutput,
    ) {
        if let Some(overlay) = self.overlay.as_mut()
            && overlay.wl_surface() == surface
        {
            overlay.output = Some(output.clone());
        }
    }

    // A layer surface belongs to one monitor and the card stays on it
    // for the gesture (decision 7): a leave changes nothing.
    fn surface_leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }
}

impl LayerShellHandler for App {
    fn closed(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _layer: &LayerSurface) {
        self.overlay_hide("closed by compositor");
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _serial: u32,
    ) {
        // The overlay and its text system are sibling fields: borrow
        // them together so the redraw draws through the frozen
        // decision.
        let App { overlay, text, .. } = self;
        if let Some(overlay) = overlay.as_mut() {
            let (width, height) = configure.new_size;
            overlay.on_configure(width, height, text);
            match overlay.card() {
                Some(card) => eprintln!(
                    "airlock daemon: overlay configured {}x{} ({} rows)",
                    width,
                    height,
                    card.model.rows.len()
                ),
                // The placeholder's configure: the first update has not
                // arrived, so there is no card to size or draw yet.
                None => eprintln!(
                    "airlock daemon: overlay configured {}x{} (no card yet)",
                    width, height
                ),
            }
        }
    }
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

// The shortcuts-inhibit proxies carry no state Airlock tracks; the
// inhibitor's active/inactive events are logged because they are the
// hardware-visible proof the gesture grab engaged.
impl cctk::wayland_client::Dispatch<ZwpKeyboardShortcutsInhibitManagerV1, ()> for App {
    fn event(
        _state: &mut Self,
        _proxy: &ZwpKeyboardShortcutsInhibitManagerV1,
        _event: ksi_manager::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        // This interface has no events.
    }
}

impl cctk::wayland_client::Dispatch<ZwpKeyboardShortcutsInhibitorV1, ()> for App {
    fn event(
        _state: &mut Self,
        _proxy: &ZwpKeyboardShortcutsInhibitorV1,
        event: ksi_inhibitor::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            ksi_inhibitor::Event::Active => {
                eprintln!("airlock daemon: keyboard shortcuts inhibited");
            }
            ksi_inhibitor::Event::Inactive => {
                eprintln!("airlock daemon: keyboard shortcuts uninhibited");
            }
            _ => {}
        }
    }
}

// The blur protocol's proxies (cosmic-glass, 2026-11-29). sctk 0.20 has
// no delegate macro for either interface, so both are hand-written like
// the shortcuts-inhibit pair above. The manager's one event is its
// capabilities; the surface object has none.
impl cctk::wayland_client::Dispatch<ExtBackgroundEffectManagerV1, ()> for App {
    fn event(
        state: &mut Self,
        _proxy: &ExtBackgroundEffectManagerV1,
        event: blur_manager::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let blur_manager::Event::Capabilities { flags } = event {
            state.blur_capable = blur_capable(flags);
        }
    }
}

impl cctk::wayland_client::Dispatch<ExtBackgroundEffectSurfaceV1, ()> for App {
    fn event(
        _state: &mut Self,
        _proxy: &ExtBackgroundEffectSurfaceV1,
        _event: blur_surface::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        // This interface has no events.
    }
}

// Each blur region is a `wl_region`, created and destroyed with the
// request that carries it. The interface has no events.
impl cctk::wayland_client::Dispatch<cctk::wayland_client::protocol::wl_region::WlRegion, ()>
    for App
{
    fn event(
        _state: &mut Self,
        _proxy: &cctk::wayland_client::protocol::wl_region::WlRegion,
        _event: cctk::wayland_client::protocol::wl_region::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        // This interface has no events.
    }
}

// The corner-radius binding's two objects (cosmic-glass, 2026-11-29), the
// same shape: neither has events.
impl cctk::wayland_client::Dispatch<corner_radius::CosmicCornerRadiusManagerV1, ()> for App {
    fn event(
        _state: &mut Self,
        _proxy: &corner_radius::CosmicCornerRadiusManagerV1,
        _event: corner_radius::ManagerEvent,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        // This interface has no events.
    }
}

impl cctk::wayland_client::Dispatch<corner_radius::CosmicCornerRadiusLayerV1, ()> for App {
    fn event(
        _state: &mut Self,
        _proxy: &corner_radius::CosmicCornerRadiusLayerV1,
        _event: corner_radius::LayerEvent,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        // This interface has no events.
    }
}

impl App {
    /// Unmaps the overlay if one is up. Dropping the layer surface is the
    /// unmap: its `Drop` destroys the role object.
    pub(crate) fn overlay_hide(&mut self, reason: &str) {
        if self.overlay.take().is_some() {
            eprintln!("airlock daemon: overlay unmapped ({reason})");
        }
    }

    /// The overlay row under a surface-local logical `position` and the
    /// window that row shows, resolved together against the live model
    /// at event receipt: the only place the live model is reachable, so
    /// the handle crossing the queue is the one the user saw, whatever a
    /// same-batch drain does to the model afterwards. `(None, None)` is
    /// off-card, in a gap, with no overlay mapped, or before the card's
    /// first update; a continuation row yields `(Some(row), None)`:
    /// addressable for the crossing policy, inert as a selection target.
    /// Positions are logical; hit-testing takes device pixels
    /// (logical × scale).
    fn overlay_row_handle_at(&self, position: (f64, f64)) -> (Option<usize>, Option<Handle>) {
        let Some(card) = self.overlay.as_ref().and_then(|overlay| overlay.card()) else {
            return (None, None);
        };
        let (x, y) = position;
        let scale = card.scale as f64;
        // The axis rides the shown model: a horizontal card addresses
        // cells, a vertical one rows: the geometry the user saw.
        let cell = if card.model.horizontal {
            card.model.cell_at(x * scale, y * scale, card.scale)
        } else {
            card.model.row_at(x * scale, y * scale, card.scale)
        };
        (cell, cell.and_then(|row| self.overlay_row_handle(row)))
    }

    /// The window the live model's `row` shows (the event-time
    /// resolution a Ctrl+N digit press or a pointer press addresses),
    /// or `None` when no overlay is mapped, the card has not arrived,
    /// `row` is past the model's end, or the row is a continuation
    /// affordance. Rev 5: headers resolve like every row: the divider
    /// rule is gone.
    fn overlay_row_handle(&self, row: usize) -> Option<Handle> {
        self.overlay
            .as_ref()
            .and_then(|overlay| overlay.card())
            .and_then(|card| card.model.rows.get(row)?.handle)
    }

    /// The card row whose disclosure caret contains `position`
    /// (disclosure, 2026-11-30): the caret column the last paint
    /// recorded, tested against the same model and scale the press
    /// addressed, so the target is exactly the mark the user saw and a
    /// caret the paint clipped is no target at all. `None` off the
    /// column, on every row without a caret, and with no card shown:
    /// the press falls through to ordinary activation.
    fn overlay_caret_target_at(&self, position: (f64, f64)) -> Option<usize> {
        let card = self.overlay.as_ref()?.card()?;
        let (x, y) = position;
        let scale = card.scale as f64;
        card.model
            .caret_zone_at(&card.caret_left, x * scale, y * scale, card.scale)
    }

    /// The close request a press at `position` carries (`close-window`,
    /// `group-close`): the ×-zone hit-test evaluated against the live
    /// model at event receipt, the same (x, y, scale) the row hit-test
    /// uses, so the zone is exactly what the user saw (a vertical row's
    /// hint band, a horizontal tile's top-right corner), resolved to
    /// the row's own handle and whether it is an app row. `None` off
    /// the zone, on a continuation row, or with no card shown: the
    /// press falls through to ordinary activation.
    fn overlay_close_target_at(&self, position: (f64, f64)) -> Option<(Handle, bool)> {
        let card = self.overlay.as_ref()?.card()?;
        let (x, y) = position;
        let scale = card.scale as f64;
        let row = card.model.close_zone_at(x * scale, y * scale, card.scale)?;
        card.model.close_target(row)
    }

    /// The scroll bar's grab at a press on `position` (list-scroll,
    /// 2026-11-29): the pointer's logical distance into the thumb, when
    /// the live model's bar answers the hit test. `None` with no bar,
    /// off it, or before the card arrives: the press falls through to
    /// the ordinary row targets.
    fn overlay_scrollbar_grab_at(&self, position: (f64, f64)) -> Option<f64> {
        let card = self.overlay.as_ref()?.card()?;
        let (x, y) = position;
        let scale = card.scale as f64;
        if !card.model.scrollbar_at(x * scale, y * scale, card.scale) {
            return None;
        }
        let thumb_top = card.model.scrollbar?.thumb.1 as f64;
        Some((y - thumb_top).max(0.0))
    }

    /// Whether a wheel click rolls the live card (list-scroll revision,
    /// 2026-11-30). With no card up it is `false`: the step the boundary
    /// queues then finds nothing open to step.
    fn overlay_rolls(&self) -> bool {
        self.overlay
            .as_ref()
            .and_then(|overlay| overlay.card())
            .is_some_and(|card| card.model.rolls())
    }

    /// The window a held drag names at `position` (list-scroll revision,
    /// 2026-11-30): the live model's bar maps the carried thumb top
    /// (`y − grab offset`, the pointer's own carry) onto the nearest
    /// whole window. `None` when no bar stands, so a card that left
    /// mid-drag ends it.
    fn overlay_scroll_start_at(&self, position: (f64, f64), grab: f64) -> Option<usize> {
        let card = self.overlay.as_ref()?.card()?;
        let bar = card.model.scrollbar?;
        let thumb_top = (position.1 - grab).round().max(0.0) as u32;
        Some(bar.start_at(thumb_top))
    }

    /// The window the live model's Nth *level-1* entry (0-based)
    /// resolves to, the event-time resolution a grouped Ctrl+N digit
    /// press addresses: an app entry carries its implied window (the
    /// app's MRU-front), a leaf itself. `None` past the ninth entry or
    /// with no card shown.
    fn overlay_app_handle(&self, n: usize) -> Option<Handle> {
        let card = self.overlay.as_ref()?.card()?;
        card.model
            .rows
            .iter()
            .filter(|row| row.kind != RowKind::Child)
            .nth(n)
            .and_then(|row| row.handle)
    }
}

cctk::sctk::delegate_compositor!(App);
cctk::sctk::delegate_keyboard!(App);
cctk::sctk::delegate_layer!(App);
cctk::sctk::delegate_output!(App);
cctk::sctk::delegate_pointer!(App);
cctk::sctk::delegate_registry!(App);
cctk::sctk::delegate_seat!(App);
cctk::sctk::delegate_shm!(App);
cctk::delegate_toplevel_info!(App);
cctk::delegate_workspace!(App);
cctk::delegate_toplevel_manager!(App);

/// Wall-clock budget for the compositor's initial state; a healthy COSMIC
/// session settles in a handful of dispatches.
pub const SETTLE_TIMEOUT: Duration = Duration::from_secs(5);

/// The size the overlay's surface is committed at before it has a card:
/// 1x1, the smallest a layer surface can be. Nothing is drawn at it: the
/// commit carries no buffer and exists to get the surface mapped, so the
/// compositor can place it on a monitor and name that monitor
/// (`wl_surface.enter`) before the first frame. The card's own size
/// arrives with the first update.
pub const PLACEHOLDER_SIZE: u32 = 1;

/// How long a fresh open waits for the compositor to name the overlay's
/// monitor (`wl_surface.enter`) before falling back to the first
/// monitor. `enter` is one roundtrip behind the flush that maps the
/// surface, so a healthy session never reaches the bound; a session that
/// does is named in the open-time log line (`fallback: no enter within
/// 50 ms`). Changing the value is a spec decision (SPEC-display-placement,
/// open questions).
pub const ENTER_WAIT: Duration = Duration::from_millis(50);

/// The render scale floor: `max(RENDER_SCALE_FLOOR, output scale)`, so
/// HiDPI outputs get native pixels instead of an upscaled blur. The floor
/// comes from the 12-px era, when the 3/2 font scale needed scale ≥ 2 to
/// keep every font pixel a whole number of device pixels; the re-pinned
/// 1× font scale is whole-pixel exact at every scale, so nothing the font
/// needs still pins it, kept unchanged pending the scale-1 hardware pass.
pub const RENDER_SCALE_FLOOR: u32 = 2;

/// A long-lived compositor connection with tracked toplevel/workspace state.
///
/// All polling is non-blocking: [`Session::poll`] reads whatever is ready
/// and dispatches it, so one thread can multiplex the compositor socket
/// with the daemon's IPC socket by interleaving polls. This is the same
/// read path `blocking_dispatch` performs internally: cosmic-comp only
/// delivers its initial toplevel batch through a socket read, never
/// through a `roundtrip` spin.
pub struct Session {
    conn: Connection,
    queue: cctk::wayland_client::EventQueue<App>,
    app: App,
    /// Set whenever dispatched events may have changed tracked state; the
    /// next [`Session::snapshot`] rebuilds and clears it.
    dirty: bool,
    /// Handles that can be passed to [`Session::activate`],
    /// refreshed with each snapshot.
    activatable: HashMap<Handle, ZcosmicToplevelHandleV1>,
}

/// The mapped switcher overlay: one layer-shell surface backed by a shared
/// memory pool, showing at most one [`OverlayModel`].
///
/// Opening the overlay creates the surface and commits it once with no
/// buffer at [`PLACEHOLDER_SIZE`]; the compositor answers with a configure
/// and only then may buffers attach (attaching earlier is a protocol
/// error). The model, the card colors, the face, the key mode, the render
/// scale and the shared-memory pool all arrive with the first [`update`],
/// once the monitor and therefore the density are known. While mapped, a
/// keyboard-shortcuts inhibitor keeps the compositor's own Alt+Tab from
/// stealing the gesture; dropping the `LayerSurface` unmaps the overlay
/// and dropping the inhibitor uninhibits.
///
/// The model is logical pixels; buffers are `scale ×` that, with
/// `set_buffer_scale` declared before the first buffer attaches, so HiDPI
/// outputs get native pixels instead of an upscaled blur.
///
/// [`update`]: Overlay::update
pub struct Overlay {
    /// Declared before `layer` so the inhibit lifts before the unmap.
    inhibitor: ksi_inhibitor::ZwpKeyboardShortcutsInhibitorV1,
    layer: LayerSurface,
    /// Created by the first update, sized for that card at its scale.
    /// `None` until then.
    pool: Option<SlotPool>,
    /// What the overlay shows; `None` between the bufferless commit and
    /// the first update, when there is nothing to draw or address.
    card: Option<Card>,
    /// The monitor the compositor named for this surface
    /// (`wl_surface.enter`); `None` until it does, and after an open
    /// created with an explicit output that has not been confirmed yet.
    output: Option<WlOutput>,
    /// Size granted by the compositor; `None` until the first configure.
    size: Option<(u32, u32)>,
    /// The requests a glass overlay asks its compositor for
    /// (cosmic-glass, 2026-11-29): `Some` exactly when the session bound
    /// both managers. Nothing is asked until an update says the card is
    /// frosted; the first such update creates the two objects, and the
    /// drop destroys them.
    glass: Option<Glass>,
    close_at: Instant,
    hard_close_at: Instant,
}

/// A glass overlay's requests (cosmic-glass, 2026-11-29): what they need
/// from the session, cloned at open, and what has been asked.
struct Glass {
    /// The session's background-effect manager: creates the effect
    /// object.
    blur_manager: ExtBackgroundEffectManagerV1,
    /// The session's corner-radius manager: creates the corner-radius
    /// object.
    corner_manager: corner_radius::CosmicCornerRadiusManagerV1,
    /// The surface's effect object, created by the first update of a
    /// frosted card: `None` until then and on a card that stays solid.
    effect: Option<ExtBackgroundEffectSurfaceV1>,
    /// The surface's corner-radius object, on the same terms as the
    /// effect object.
    corners: Option<corner_radius::CosmicCornerRadiusLayerV1>,
    /// The compositor, for the `wl_region` every blur region is.
    compositor: CompositorState,
    /// The queue handle the created objects are bound to.
    qh: QueueHandle<App>,
    /// What has been asked so far.
    plan: GlassPlan,
}

impl Glass {
    /// Sends one planned request for the overlay's `surface` and its
    /// `layer` object.
    fn send(
        &mut self,
        request: GlassRequest,
        surface: &WlSurface,
        layer: &cctk::sctk::reexports::protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
    ) {
        match request {
            GlassRequest::GetEffect => {
                self.effect = Some(
                    self.blur_manager
                        .get_background_effect(surface, &self.qh, ()),
                );
            }
            GlassRequest::Blur { width, height } => {
                // The request has copy semantics: the compositor takes
                // the region with it, so the object is destroyed at once.
                let region = self.compositor.wl_compositor().create_region(&self.qh, ());
                region.add(0, 0, extent(width), extent(height));
                if let Some(effect) = &self.effect {
                    effect.set_blur_region(Some(&region));
                }
                region.destroy();
            }
            GlassRequest::GetCorners => {
                self.corners = Some(self.corner_manager.get_corner_radius_layer(
                    layer,
                    &self.qh,
                    (),
                ));
            }
            GlassRequest::Radius { corners } => {
                if let Some(object) = &self.corners {
                    object.set_radius(corners[0], corners[1], corners[2], corners[3]);
                }
            }
            GlassRequest::DestroyCorners => {
                if let Some(object) = self.corners.take() {
                    object.destroy();
                }
            }
            GlassRequest::DestroyEffect => {
                if let Some(effect) = self.effect.take() {
                    effect.destroy();
                }
            }
        }
    }
}

/// A card extent as the `i32` a region takes: the whole range when a
/// size is past what a surface could show, never a wrap.
fn extent(pixels: u32) -> i32 {
    i32::try_from(pixels).unwrap_or(i32::MAX)
}

/// Everything the overlay paints once its first update has arrived. The
/// pieces travel together: one `Option<Card>` carries whether the overlay
/// has anything to draw, so no reader can see a model without its scale.
struct Card {
    model: OverlayModel,
    /// The card colors `model` renders with; swapped with the model so a
    /// redraw never mixes a new model with the previous palette.
    palette: ui::Palette,
    /// The text decision `model` renders with, frozen at open beside
    /// the palette: the floor or the system stack in its resolved
    /// family; swapped with the model so a redraw never repaints a card
    /// under a mid-gesture font edit.
    text: crate::text::TextDecision,
    /// The card's key-map mode (flat, vertical grouped, or the
    /// grouped-horizontal combination), swapped with the model so every
    /// key always means what the visible list shows.
    mode: ui::KeyMode,
    /// Device pixels per logical pixel this card renders at.
    scale: u32,
    /// The disclosure caret each row painted, logical x where its
    /// target begins (disclosure, 2026-11-30): filled by the last
    /// [`Overlay::draw`], empty until then, one entry per row, `None`
    /// where no caret painted. The pointer hit-tests this record, so
    /// the target is always the mark the user saw.
    caret_left: Vec<Option<u32>>,
}

/// Everything a new overlay borrows from the live session.
pub struct OverlayEnv<'a> {
    pub compositor: &'a CompositorState,
    pub layer_shell: &'a LayerShell,
    pub shortcuts: &'a ksi_manager::ZwpKeyboardShortcutsInhibitManagerV1,
    pub seat: &'a wl_seat::WlSeat,
    pub qh: &'a QueueHandle<App>,
    pub output: Option<&'a WlOutput>,
    /// The session's background-effect manager, when it bound one.
    pub blur_manager: Option<&'a ExtBackgroundEffectManagerV1>,
    /// The session's corner-radius manager, when it bound one. Private
    /// like the binding's own types: only this module builds an
    /// [`OverlayEnv`].
    corner_manager: Option<&'a corner_radius::CosmicCornerRadiusManagerV1>,
}

impl Overlay {
    /// Opens the overlay's surface (centered on `env.output`, overlay
    /// layer, exclusive keyboard interactivity) at [`PLACEHOLDER_SIZE`]
    /// with one bufferless commit, and takes the shortcuts inhibitor.
    ///
    /// The returned overlay holds no model, no scale and no pool: they
    /// arrive with the first [`update`], once the monitor the compositor
    /// placed the surface on is known and its density can be resolved.
    ///
    /// [`update`]: Overlay::update
    pub fn open(env: OverlayEnv<'_>) -> Self {
        let OverlayEnv {
            compositor,
            layer_shell,
            shortcuts,
            seat,
            qh,
            output,
            blur_manager,
            corner_manager,
        } = env;
        let surface = compositor.create_surface(qh);
        let layer = layer_shell.create_layer_surface(
            qh,
            surface,
            Layer::Overlay,
            Some(LAYER_NAMESPACE),
            output,
        );
        // No anchor edges: the surface centers in its output.
        layer.set_anchor(Anchor::empty());
        layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
        // A bufferless commit maps the surface; the compositor answers
        // with its configure, and only then may a buffer attach.
        layer.set_size(PLACEHOLDER_SIZE, PLACEHOLDER_SIZE);
        layer.commit();

        // With shortcuts inhibited, the compositor forwards Alt (and every
        // other key) to the grabbed surface instead of acting on its own
        // bindings: the release that commits the gesture arrives as a
        // modifiers event.
        let inhibitor = shortcuts.inhibit_shortcuts(layer.wl_surface(), seat, qh, ());

        let now = Instant::now();
        Self {
            inhibitor,
            layer,
            pool: None,
            card: None,
            output: None,
            size: None,
            glass: blur_manager.cloned().zip(corner_manager.cloned()).map(
                |(blur_manager, corner_manager)| Glass {
                    blur_manager,
                    corner_manager,
                    effect: None,
                    corners: None,
                    compositor: compositor.clone(),
                    qh: qh.clone(),
                    plan: GlassPlan::default(),
                },
            ),
            close_at: now + ui::CLOSE_AFTER,
            hard_close_at: now + ui::HARD_CLOSE,
        }
    }

    /// Swaps in the card `model` in the colors of `palette` under the text
    /// `decision`, at the render `scale`, frosted or solid as `frosted`
    /// says. The first update stores all of it, declares the buffer scale
    /// before any buffer attaches, creates the shared-memory pool at
    /// `scale ×` the model and requests the card's size, which draws on
    /// the next configure. Same-sized redraws happen immediately; a size
    /// change goes through `set_size` + commit and draws on the next
    /// configure. A frosted card's blur region and corner radius are
    /// requested before whichever commit follows (cosmic-glass,
    /// 2026-11-29): both are double-buffered state, so they land with the
    /// commit that shows the card.
    ///
    /// Returns whether the overlay is still mapped: a pool that cannot be
    /// created is logged, and the caller drops the overlay so the gesture
    /// keeps cycling blind, the outcome a failed surface creation has.
    // Eight inputs: the card's six frozen properties, the text system the
    // first same-size redraw paints through, and the shm only the first
    // update reads for the pool. A bundle would rename the seam without
    // shrinking it.
    #[expect(clippy::too_many_arguments)]
    pub fn update(
        &mut self,
        model: OverlayModel,
        palette: ui::Palette,
        text: crate::text::TextDecision,
        mode: ui::KeyMode,
        scale: u32,
        frosted: bool,
        system: &mut crate::text::TextSystem,
        shm: &Shm,
    ) -> bool {
        let first = self.card.is_none();
        if first {
            let len =
                model.width as usize * scale as usize * model.height as usize * scale as usize * 4;
            let Ok(pool) = SlotPool::new(len, shm) else {
                eprintln!("airlock daemon: overlay shared memory pool failed");
                return false;
            };
            self.pool = Some(pool);
            // Declared before the first buffer attaches: buffers arrive
            // at scale × logical size. The bufferless placeholder commit
            // is unaffected (buffer scale is double-buffered state).
            self.layer.wl_surface().set_buffer_scale(scale as i32);
        }
        let unchanged = self.size == Some((model.width, model.height));
        self.close_at = Instant::now() + ui::CLOSE_AFTER;
        let (width, height) = (model.width, model.height);
        let rows = model.rows.len();
        let radius = model.profile.radius;
        self.card = Some(Card {
            model,
            palette,
            text,
            mode,
            scale,
            caret_left: Vec::new(),
        });
        self.request_glass(frosted, width, height, radius);
        if !first && unchanged {
            self.draw(system);
        } else {
            // One line when the card opens or changes size. A same-size
            // redraw is every step of a gesture, so a line per redraw is
            // an unbuffered write on the input path.
            eprintln!("airlock daemon: overlay updated ({rows} rows)");
            self.layer.set_size(width, height);
            self.layer.commit();
        }
        true
    }

    /// Asks the compositor for a frosted card's blur and its corners, as
    /// [`GlassPlan`] says: nothing on a session that did not bind both
    /// managers, and nothing from a card that is solid.
    fn request_glass(&mut self, frosted: bool, width: u32, height: u32, radius: u32) {
        let Some(glass) = self.glass.as_mut().filter(|_| frosted) else {
            return;
        };
        let (surface, layer) = match self.layer.kind() {
            SurfaceKind::Wlr(layer) => (self.layer.wl_surface(), layer),
            _ => return,
        };
        for request in glass.plan.update(frosted, width, height, radius) {
            glass.send(request, surface, layer);
        }
    }

    /// Applies a configure: remember the granted size and draw. A zero
    /// dimension means "pick your own", which for this surface is the model
    /// size. Before the first update there is no model to size or draw:
    /// the placeholder's configure records nothing, whichever order it and
    /// the first update arrive in.
    pub fn on_configure(&mut self, width: u32, height: u32, system: &mut crate::text::TextSystem) {
        let Some(card) = self.card.as_mut() else {
            return;
        };
        let width = if width == 0 { card.model.width } else { width };
        let height = if height == 0 {
            card.model.height
        } else {
            height
        };
        self.size = Some((width, height));
        self.draw(system);
    }

    /// Whether the idle close deadline has passed at `now`.
    pub fn expired(&self, now: Instant) -> bool {
        now >= self.close_at
    }

    /// Whether the hard close deadline has passed at `now`.
    pub fn hard_expired(&self, now: Instant) -> bool {
        now >= self.hard_close_at
    }

    /// Pushes the idle close deadline out again; called for every gesture
    /// input so the timeout only bites when input has truly gone quiet.
    pub fn touch(&mut self) {
        self.close_at = Instant::now() + ui::CLOSE_AFTER;
    }

    /// The card being shown, or `None` before the first update.
    fn card(&self) -> Option<&Card> {
        self.card.as_ref()
    }

    /// The overlay's surface, for matching keyboard focus events.
    pub fn wl_surface(&self) -> &WlSurface {
        self.layer.wl_surface()
    }

    /// Renders the card into a fresh buffer and commits it, text through
    /// the decision frozen at open. A no-op before the first configure;
    /// draw failures are logged and leave the surface as-is: the next
    /// press retries with a fresh pool slot.
    fn draw(&mut self, system: &mut crate::text::TextSystem) {
        let Some((width, height)) = self.size else {
            return;
        };
        let (Some(card), Some(pool)) = (self.card.as_mut(), self.pool.as_mut()) else {
            return;
        };
        // Buffers carry device pixels: logical size × render scale.
        let (bw, bh) = (width * card.scale, height * card.scale);
        let stride = bw.saturating_mul(4);
        let Ok((buffer, canvas)) = pool.create_buffer(
            bw as i32,
            bh as i32,
            stride as i32,
            wl_shm::Format::Argb8888,
        ) else {
            eprintln!("airlock daemon: overlay buffer allocation failed");
            return;
        };
        let caret_left = ui::render(
            &card.model,
            canvas,
            bw,
            bh,
            stride,
            card.scale,
            &card.palette,
            ui::text_backend(&card.text, system),
        );
        // The pointer's caret targets follow the paint: a press addresses
        // the marks this frame drew, never a title layout re-derived.
        card.caret_left = caret_left;
        let surface = self.layer.wl_surface();
        surface.damage_buffer(0, 0, bw as i32, bh as i32);
        if let Err(err) = buffer.attach_to(surface) {
            eprintln!("airlock daemon: overlay buffer attach failed: {err}");
            return;
        }
        self.layer.commit();
    }
}

impl Drop for Overlay {
    /// Sends the inhibitor's destroy request: dropping the proxy alone does
    /// not uninhibit, and a leaked inhibitor would keep the compositor
    /// swallowing its own keyboard shortcuts after the overlay is gone.
    /// A glass overlay then releases its corner object and its effect
    /// object, in that order, before the surface they shape goes: the
    /// blur leaves with the card. The layer surface (and the unmap)
    /// follows in field drops.
    fn drop(&mut self) {
        self.inhibitor.destroy();
        let Some(glass) = self.glass.as_mut() else {
            return;
        };
        if let SurfaceKind::Wlr(layer) = self.layer.kind() {
            for request in glass.plan.teardown() {
                glass.send(request, self.layer.wl_surface(), layer);
            }
        }
    }
}

impl Session {
    /// Connects to the compositor and binds every protocol Airlock needs.
    ///
    /// # Errors
    ///
    /// Fails with [`SessionError::MissingProtocol`] naming the first
    /// missing protocol when the compositor is not COSMIC-compatible.
    pub fn connect() -> Result<Self, SessionError> {
        let conn = Connection::connect_to_env().map_err(SessionError::Connect)?;
        let (globals, event_queue) = registry_queue_init(&conn).map_err(SessionError::Globals)?;
        let qh = event_queue.handle();

        let registry_state = RegistryState::new(&globals);
        let toplevel_info_state = match ToplevelInfoState::try_new(&registry_state, &qh) {
            Some(state) => state,
            None => {
                // try_new only fails when the foreign toplevel list global is
                // absent; every other gap is caught by check_protocols below.
                return Err(SessionError::MissingProtocol(MissingProtocol {
                    interface: "ext_foreign_toplevel_list_v1",
                    needed_for: "tracking open windows",
                }));
            }
        };
        let toplevel_manager_state = ToplevelManagerState::try_new(&registry_state, &qh);
        let workspace_state = WorkspaceState::new(&registry_state, &qh);

        let toplevel_info_version = toplevel_info_state
            .cosmic_toplevel_info
            .as_ref()
            .map(|info| info.version());
        check_protocols(
            true,
            toplevel_info_version,
            workspace_state.workspace_manager().get().is_ok(),
            toplevel_manager_state.is_some(),
        )
        .map_err(SessionError::MissingProtocol)?;

        // Overlay plumbing, bound after the COSMIC checks so a non-COSMIC
        // compositor still gets the diagnostic that names the real gap.
        let compositor = CompositorState::bind(&globals, &qh).map_err(|_| {
            SessionError::MissingProtocol(MissingProtocol {
                interface: "wl_compositor",
                needed_for: "the switcher overlay",
            })
        })?;
        let layer_shell = LayerShell::bind(&globals, &qh).map_err(|_| {
            SessionError::MissingProtocol(MissingProtocol {
                interface: "zwlr_layer_shell_v1",
                needed_for: "the switcher overlay",
            })
        })?;
        let shm = Shm::bind(&globals, &qh).map_err(|_| {
            SessionError::MissingProtocol(MissingProtocol {
                interface: "wl_shm",
                needed_for: "the switcher overlay",
            })
        })?;
        let shortcuts_inhibit = globals
            .bind::<ZwpKeyboardShortcutsInhibitManagerV1, App, ()>(&qh, 1..=1, ())
            .map_err(|_| {
                SessionError::MissingProtocol(MissingProtocol {
                    interface: "zwp_keyboard_shortcuts_inhibit_manager_v1",
                    needed_for: "receiving Alt+Tab on the switcher overlay",
                })
            })?;
        let seat_state = SeatState::new(&globals, &qh);
        // The hand cursor is an optional protocol: a compositor without
        // `wp_cursor_shape_v1` keeps the cursor it was showing, and every
        // shape request is skipped (`None` carries that contract).
        let cursor_shapes = CursorShapeManager::bind(&globals, &qh).ok();
        // The blur manager is optional the same way (cosmic-glass,
        // 2026-11-29): a compositor without `ext_background_effect_v1`
        // binds `None`, and the daemon's resolution keeps the card solid.
        let blur_manager = globals
            .bind::<ExtBackgroundEffectManagerV1, App, ()>(&qh, 1..=1, ())
            .ok();
        // The corner-radius manager only helps at version 2, the version
        // that creates objects for layer surfaces: a compositor offering
        // version 1 alone binds `None`, and the card is solid.
        let corner_manager = globals
            .bind::<corner_radius::CosmicCornerRadiusManagerV1, App, ()>(&qh, 2..=2, ())
            .ok();

        let toplevel_manager_state =
            toplevel_manager_state.expect("check_protocols verified the manager global");

        let app = App {
            output_state: OutputState::new(&globals, &qh),
            toplevel_info_state,
            toplevel_manager_state,
            workspace_state,
            seat_state,
            compositor,
            layer_shell,
            shm,
            shortcuts_inhibit,
            seat: None,
            keyboard: None,
            pointer: None,
            cursor_shapes,
            shape_device: None,
            blur_manager,
            blur_capable: false,
            corner_manager,
            shift_held: false,
            ctrl_held: false,
            alt_held: false,
            overlay: None,
            text: crate::text::TextSystem::empty(),
            gesture_inputs: Vec::new(),
            pointer_inputs: Vec::new(),
            drag: None,
            wheel_residual: 0,
            last_notch: None,
            registry_state,
            workspace_ids: HashMap::new(),
            next_workspace_id: 0,
            toplevel_ids: HashMap::new(),
            next_toplevel_id: 0,
            output_ids: HashMap::new(),
            next_output_id: 0,
            info_done: false,
            workspace_done: false,
        };

        // The queue handle is recreated for the App type the session owns;
        // the original `qh` shares the same underlying queue.
        Ok(Self {
            queue: event_queue,
            conn,
            app,
            dirty: true,
            activatable: HashMap::new(),
        })
    }

    /// Pumps the compositor socket without blocking.
    ///
    /// Returns whether anything was dispatched, so callers can distinguish
    /// activity from a quiet poll for their own pacing.
    ///
    /// # Errors
    ///
    /// Fails with [`SessionError::Connection`] when the compositor socket
    /// is gone (for example after a compositor crash).
    pub fn poll(&mut self) -> Result<bool, SessionError> {
        let Self {
            conn,
            queue,
            app,
            dirty,
            ..
        } = self;
        let mut activity = false;
        if let Some(guard) = queue.prepare_read() {
            match guard.read() {
                Ok(_) => activity = true,
                Err(WaylandError::Io(err)) if err.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(err) => return Err(SessionError::Connection(err)),
            }
        }
        let dispatched = queue
            .dispatch_pending(app)
            .map_err(SessionError::Dispatch)?;
        if dispatched > 0 {
            activity = true;
            *dirty = true;
        }
        // Handlers dispatch new requests (lazy binds, info attachments) that
        // must reach the compositor before it sends the follow-up state;
        // blocking_dispatch flushes every pass and so must this loop.
        conn.flush().map_err(SessionError::Connection)?;
        Ok(activity)
    }

    /// Waits until the compositor has delivered its initial state.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::NotSettled`] when `timeout` elapses first.
    pub fn wait_until_settled(&mut self, timeout: Duration) -> Result<(), SessionError> {
        let deadline = Instant::now() + timeout;
        while !(self.app.info_done && self.app.workspace_done) {
            if Instant::now() >= deadline {
                return Err(SessionError::NotSettled);
            }
            self.poll()?;
            thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    }

    /// Whether dispatched events have changed tracked state since the last
    /// [`Session::snapshot`].
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Translates the tracked cctk state into plain types.
    ///
    /// Ids are persistent for the session's lifetime. Toplevels without a
    /// `zcosmic_toplevel_handle_v1` are dropped: they cannot be activated,
    /// so offering them to the switcher would be a dead end.
    pub fn snapshot(&mut self) -> Snapshot {
        self.dirty = false;

        // Monitors first: later modules resolve every monitor set against
        // this list, and the toolkit's bind order is the fallback order
        // placement uses. Ids are stable for the session, like every
        // other plain id.
        let output_state = &self.app.output_state;
        let outputs: Vec<(wl_output::WlOutput, Option<OutputFacts>)> = output_state
            .outputs()
            .map(|output| {
                let facts = output_state.info(&output).map(|info| OutputFacts {
                    name: info.name,
                    logical_size: info.logical_size,
                    scale: info.scale_factor,
                });
                (output, facts)
            })
            .collect();
        let live_outputs: HashSet<wl_output::WlOutput> =
            outputs.iter().map(|(output, _)| output.clone()).collect();
        self.app
            .output_ids
            .retain(|output, _| live_outputs.contains(output));
        let mut plain_outputs = Vec::with_capacity(outputs.len());
        for (output, facts) in outputs {
            let id = self.app.output_id(&output);
            plain_outputs.push(plain_output(id, facts));
        }

        // Monitor sets per workspace: a group names its outputs and its
        // member workspaces, so a workspace's set is the union of every
        // group that lists it. Under "workspaces span displays" each
        // monitor's copy names its own monitor, the distinction workspace
        // resolution counts by.
        let groups: Vec<(Vec<wl_output::WlOutput>, Vec<ExtWorkspaceHandleV1>)> = self
            .app
            .workspace_state
            .workspace_groups()
            .map(|group| {
                (
                    group.outputs.clone(),
                    group.workspaces.iter().cloned().collect(),
                )
            })
            .collect();

        // Clone the protocol state first: the identity maps mutate while
        // translating, and both borrow `app`.
        let workspaces: Vec<_> = self
            .app
            .workspace_state
            .workspaces()
            .map(|ws| {
                (
                    ws.handle.clone(),
                    ws.name.clone(),
                    ws.coordinates.clone(),
                    ws.state,
                )
            })
            .collect();
        let live_workspaces: HashSet<ExtWorkspaceHandleV1> = workspaces
            .iter()
            .map(|(handle, ..)| handle.clone())
            .collect();
        self.app
            .workspace_ids
            .retain(|handle, _| live_workspaces.contains(handle));

        // Every workspace the compositor marks active is visible on some
        // output: one per output under "workspaces per display", one per
        // output set under "workspaces span displays" (which carries a
        // copy of each workspace per output). A window is "here" when it
        // sits on any of them, so dropping all but one (the old
        // `active`) hid the other display's windows from the switcher.
        let mut visible = Vec::new();
        let mut plain_workspaces = Vec::with_capacity(workspaces.len());
        for (handle, name, coordinates, state) in &workspaces {
            let id = self.app.workspace_id(handle);
            if state.contains(ExtWorkspaceState::Active) {
                visible.push(id);
            }
            let mut outputs = HashSet::new();
            for (group_outputs, members) in &groups {
                if members.contains(handle) {
                    for output in group_outputs {
                        outputs.insert(self.app.output_id(output));
                    }
                }
            }
            plain_workspaces.push(Workspace {
                id,
                name: name.clone(),
                coordinates: coordinates.clone(),
                outputs,
            });
        }

        let toplevels: Vec<_> = self
            .app
            .toplevel_info_state
            .toplevels()
            .map(|info| {
                (
                    info.foreign_toplevel.clone(),
                    info.title.clone(),
                    info.app_id.clone(),
                    info.state.clone(),
                    info.workspace.clone(),
                    info.output.clone(),
                    info.cosmic_toplevel.clone(),
                )
            })
            .collect();
        let live_toplevels: HashSet<ExtForeignToplevelHandleV1> = toplevels
            .iter()
            .map(|(handle, ..)| handle.clone())
            .collect();
        self.app
            .toplevel_ids
            .retain(|handle, _| live_toplevels.contains(handle));

        self.activatable.clear();
        let mut plain_toplevels = Vec::with_capacity(toplevels.len());
        for (foreign, title, app_id, state, workspaces, window_outputs, cosmic) in toplevels {
            let Some(cosmic) = cosmic else { continue };
            let handle = self.app.toplevel_id(&foreign);
            let plain_workspaces = workspaces
                .iter()
                .map(|ws| self.app.workspace_id(ws))
                .collect();
            let window_outputs = window_outputs
                .iter()
                .map(|output| self.app.output_id(output))
                .collect();
            self.activatable.insert(handle, cosmic);
            plain_toplevels.push(Toplevel {
                handle,
                title,
                app_id,
                state: map_state(&state),
                workspaces: plain_workspaces,
                outputs: window_outputs,
                // MRU ticks are daemon state, stamped on top later.
                last_activated: 0,
            });
        }

        Snapshot {
            toplevels: plain_toplevels,
            workspaces: plain_workspaces,
            outputs: plain_outputs,
            visible,
        }
    }

    /// Asks the compositor to focus `handle`.
    ///
    /// Returns `false` when `handle` is not in the current snapshot (a
    /// window that closed between selection and activation) or no seat has
    /// arrived yet.
    ///
    /// # Errors
    ///
    /// Fails with [`SessionError::Connection`] when the request cannot be
    /// flushed.
    pub fn activate(&self, handle: Handle) -> Result<bool, SessionError> {
        let Some(toplevel) = self.activatable.get(&handle) else {
            return Ok(false);
        };
        let Some(seat) = self.app.seat.as_ref() else {
            return Ok(false);
        };
        self.app
            .toplevel_manager_state
            .manager
            .activate(toplevel, seat);
        self.conn.flush().map_err(SessionError::Connection)?;
        Ok(true)
    }

    /// Asks the compositor to close `handle`: the polite `close`
    /// request on the toplevel manager (the window decides whether and
    /// how it closes; a refused close leaves the card as it was).
    ///
    /// Returns `false` when `handle` is not in the current snapshot (a
    /// window that already closed): nothing to ask.
    ///
    /// # Errors
    ///
    /// Fails with [`SessionError::Connection`] when the request cannot
    /// be flushed.
    pub fn close(&self, handle: Handle) -> Result<bool, SessionError> {
        let Some(toplevel) = self.activatable.get(&handle) else {
            return Ok(false);
        };
        self.app.toplevel_manager_state.manager.close(toplevel);
        self.conn.flush().map_err(SessionError::Connection)?;
        Ok(true)
    }

    /// Opens the overlay's surface: bufferless, at [`PLACEHOLDER_SIZE`],
    /// and created with `output` as the monitor. `None` lets the
    /// compositor place it itself, which on COSMIC means the monitor the
    /// pointer is on; the open path passes `None` and reads the monitor
    /// back through [`Session::await_display`]. An already-mapped overlay
    /// is left alone, so a late surface (a seat that arrived mid-gesture,
    /// or one the compositor dropped) is the only thing this creates.
    ///
    /// Without a seat there is no gesture to protect and no inhibitor to
    /// take: the press keeps cycling focus blind, as before.
    pub fn overlay_open(&mut self, output: Option<&WlOutput>) {
        if self.app.overlay.is_some() {
            return;
        }
        let Some(seat) = self.app.seat.clone() else {
            eprintln!("airlock daemon: overlay skipped: no seat yet");
            return;
        };
        let qh = self.queue.handle();
        let overlay = Overlay::open(OverlayEnv {
            compositor: &self.app.compositor,
            layer_shell: &self.app.layer_shell,
            shortcuts: &self.app.shortcuts_inhibit,
            seat: &seat,
            qh: &qh,
            output,
            blur_manager: self.app.blur_manager.as_ref(),
            corner_manager: self.app.corner_manager.as_ref(),
        });
        eprintln!("airlock daemon: overlay surface opened");
        self.app.overlay = Some(overlay);
        let _ = self.conn.flush();
    }

    /// Waits up to `wait` for the compositor to name the overlay's
    /// monitor, and answers where the card opened.
    ///
    /// Returns the entered monitor as soon as it is recorded, and never
    /// later than `wait`. Pays no wait at all when no surface is up (no
    /// seat, or the open failed) or when the connection is gone: the
    /// blind-cycling press and the dead socket both fall back at once.
    pub fn await_display(&mut self, wait: Duration) -> DisplayChoice {
        let entered = self.wait_for_enter(wait);
        let first = self
            .app
            .output_state
            .outputs()
            .next()
            .map(|output| self.app.output_id(&output));
        choose_display(entered, first)
    }

    /// The monitor `wl_surface.enter` recorded for the overlay, polling
    /// like [`Session::wait_until_settled`] up to `wait`.
    fn wait_for_enter(&mut self, wait: Duration) -> Option<OutputId> {
        self.app.overlay.as_ref()?;
        let deadline = Instant::now() + wait;
        loop {
            if let Some(output) = self.overlay_output() {
                return Some(self.app.output_id(&output));
            }
            if Instant::now() >= deadline {
                return None;
            }
            if self.poll().is_err() {
                return None;
            }
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// The monitor the mapped overlay's surface is on, as the
    /// compositor named it; `None` when no surface is mapped or it has
    /// not been named yet.
    pub fn overlay_output(&self) -> Option<WlOutput> {
        self.app.overlay.as_ref()?.output.clone()
    }

    /// The monitor a [`DisplayChoice`] names, as the protocol proxy the
    /// scale and width readers take. An entered monitor resolves through
    /// the identity map, so the choice survives the surface that named it
    /// (a re-opened surface lands on the same monitor); no monitors
    /// yields `None` and the callers' own fallbacks.
    pub fn display_output(&self, choice: DisplayChoice) -> Option<WlOutput> {
        match choice {
            DisplayChoice::Entered(id) | DisplayChoice::First(id) => self
                .app
                .output_ids
                .iter()
                .find_map(|(output, mapped)| (*mapped == id).then(|| output.clone())),
            DisplayChoice::NoOutputs => None,
        }
    }

    /// What this session's compositor offers the glass card, read once
    /// at open beside the palette and frozen with it: each part from its
    /// real binding. All false is the solid card.
    pub fn glass_support(&self) -> GlassSupport {
        glass_support_from(
            self.app.blur_manager.is_some(),
            self.app.blur_capable,
            self.app.corner_manager.is_some(),
        )
    }

    /// The logical width a monitor reported: what `columns = "auto"`
    /// resolves its tile budget against and what a pixel `width` past it
    /// clamps to. `None` when the monitor has reported none (the caller
    /// falls back to a 1080p width). Resolved once at open, from the
    /// monitor the card opened on, and frozen for the gesture.
    pub fn output_logical_width_for(&self, output: Option<&WlOutput>) -> Option<u32> {
        output
            .and_then(|output| {
                output
                    .data::<OutputData>()
                    .and_then(|data| data.with_output_info(|info| info.logical_size))
            })
            .and_then(|size| logical_width_from(Some(size)))
    }

    /// The render scale for a monitor: `max(2, output scale)`, so HiDPI
    /// outputs get native pixels instead of an upscaled blur, and the
    /// floor for no monitor at all. Read once at open, from the monitor
    /// the card opened on, and frozen for the gesture: the monitor is
    /// named once and the card cannot move afterwards.
    pub fn render_scale_for(&self, output: Option<&WlOutput>) -> u32 {
        output
            .and_then(|output| output.data::<OutputData>().map(|data| data.scale_factor()))
            .map_or(RENDER_SCALE_FLOOR, render_scale_from)
    }

    /// Refreshes the mapped overlay with `model` in the card colors of
    /// `palette` under the text `decision`, at the session's frozen
    /// `scale`, asking the compositor to blur behind it when `frosted`.
    /// Update-only: the surface is opened by
    /// [`Session::overlay_open`] before anything is drawn, and a press
    /// with no surface up draws nothing. A pool that cannot be created
    /// drops the overlay, so the press keeps cycling focus.
    pub fn overlay_show(
        &mut self,
        model: OverlayModel,
        palette: ui::Palette,
        text: crate::text::TextDecision,
        mode: ui::KeyMode,
        scale: u32,
        frosted: bool,
    ) {
        // The overlay and its text system are sibling fields: borrow
        // them together so a refresh draws through the decision it
        // freezes.
        let mut mapped = true;
        {
            let App {
                overlay,
                text: system,
                shm,
                ..
            } = &mut self.app;
            if let Some(overlay) = overlay.as_mut() {
                mapped = overlay.update(model, palette, text, mode, scale, frosted, system, shm);
            }
        }
        if !mapped {
            // The gesture keeps cycling blind, as it would have if the
            // surface had never been created.
            self.app.overlay_hide("shared memory pool failed");
        }
        let _ = self.conn.flush();
    }

    /// Unmaps the overlay if one is up.
    pub fn overlay_hide(&mut self, reason: &str) {
        self.app.overlay_hide(reason);
    }

    /// Installs the daemon's font scan (OQ 1: one scan at startup, paid
    /// at login). The connection starts with an empty system so
    /// `airlock list` never scans, and an empty system is itself the
    /// zero-fonts floor's marker.
    pub fn set_text_system(&mut self, system: crate::text::TextSystem) {
        self.app.text = system;
    }

    /// The daemon's text system: the model builders and the overlay's
    /// draws borrow it.
    pub fn text_system(&mut self) -> &mut crate::text::TextSystem {
        &mut self.app.text
    }

    /// Idle and hard close deadlines of a mapped overlay, as
    /// `(idle_expired, hard_expired)`; `None` when no overlay is up. The
    /// daemon owns the closing policy because the Alt state it tracks
    /// decides whether an idle expiry should bite.
    pub fn overlay_deadlines(&self) -> Option<(bool, bool)> {
        let now = Instant::now();
        self.app
            .overlay
            .as_ref()
            .map(|overlay| (overlay.expired(now), overlay.hard_expired(now)))
    }

    /// Pushes the overlay's idle deadline out again.
    pub fn overlay_touch(&mut self) {
        if let Some(overlay) = self.app.overlay.as_mut() {
            overlay.touch();
        }
    }

    /// Drains gesture inputs queued by keyboard handlers during dispatch.
    pub fn take_gesture_inputs(&mut self) -> Vec<GestureInput> {
        std::mem::take(&mut self.app.gesture_inputs)
    }

    /// Drains pointer inputs queued by the pointer handler during
    /// dispatch, beside the gesture inputs.
    pub fn take_pointer_inputs(&mut self) -> Vec<PointerInput> {
        std::mem::take(&mut self.app.pointer_inputs)
    }
}

/// Connects to the compositor, waits for initial state, and returns the
/// rendered snapshot for `airlock list`.
pub fn list() -> Result<String, SessionError> {
    let mut session = Session::connect()?;
    session.wait_until_settled(SETTLE_TIMEOUT)?;
    Ok(format_snapshot(&session.snapshot()))
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn check_passes_when_all_protocols_present() {
        assert_eq!(check_protocols(true, Some(3), true, true), Ok(()));
    }

    /// The dev overlay's namespace (dev-identity spec, 2026-11-29):
    /// compositor tooling can tell a dev card from the release's.
    #[cfg(feature = "dev-identity")]
    #[test]
    fn the_dev_overlay_namespaces_itself_airlock_dev() {
        assert_eq!(LAYER_NAMESPACE, "airlock-dev");
    }

    /// The release namespace is byte-stable (dev-identity spec,
    /// 2026-11-29); a dev-form leak into the release build fails here.
    #[cfg(not(feature = "dev-identity"))]
    #[test]
    fn the_release_overlay_namespaces_itself_airlock() {
        assert_eq!(LAYER_NAMESPACE, "airlock");
    }

    #[test]
    fn missing_foreign_toplevel_list_is_named() {
        let err = check_protocols(false, Some(3), true, true).unwrap_err();
        assert_eq!(err.interface, "ext_foreign_toplevel_list_v1");
    }

    #[test]
    fn missing_toplevel_info_is_named() {
        let err = check_protocols(true, None, true, true).unwrap_err();
        assert_eq!(err.interface, "zcosmic_toplevel_info_v1");
    }

    #[test]
    fn toplevel_info_below_v3_is_named() {
        let err = check_protocols(true, Some(2), true, true).unwrap_err();
        assert!(err.interface.contains("zcosmic_toplevel_info_v1"));
        assert!(err.interface.contains("3"));
    }

    #[test]
    fn missing_workspace_manager_is_named() {
        let err = check_protocols(true, Some(3), false, true).unwrap_err();
        assert_eq!(err.interface, "ext_workspace_manager_v1");
    }

    #[test]
    fn missing_toplevel_manager_is_named() {
        let err = check_protocols(true, Some(3), true, false).unwrap_err();
        assert_eq!(err.interface, "zcosmic_toplevel_manager_v1");
    }

    #[test]
    fn map_state_translates_each_flag() {
        let states = HashSet::from([
            CosmicState::Maximized,
            CosmicState::Minimized,
            CosmicState::Activated,
            CosmicState::Fullscreen,
            CosmicState::Sticky,
        ]);
        let mapped = map_state(&states);
        assert!(mapped.contains(crate::switcher::State::MAXIMIZED));
        assert!(mapped.contains(crate::switcher::State::MINIMIZED));
        assert!(mapped.contains(crate::switcher::State::ACTIVATED));
        assert!(mapped.contains(crate::switcher::State::FULLSCREEN));
        assert!(mapped.contains(crate::switcher::State::STICKY));
    }

    #[test]
    fn map_state_empty_input_maps_to_no_flags() {
        let mapped = map_state(&HashSet::new());
        assert!(!mapped.contains(crate::switcher::State::MINIMIZED));
        assert!(!mapped.contains(crate::switcher::State::ACTIVATED));
    }

    fn monitor(
        id: u64,
        name: Option<&str>,
        size: Option<(i32, i32)>,
        scale: i32,
    ) -> crate::switcher::Output {
        crate::switcher::Output {
            id: OutputId(id),
            name: name.map(str::to_owned),
            logical_size: size,
            scale,
        }
    }

    #[test]
    fn identity_assigns_ids_in_first_seen_order() {
        let mut ids = HashMap::new();
        let mut next = 0;
        assert_eq!(
            stable_id(&mut ids, &mut next, &7u64, WorkspaceId),
            WorkspaceId(1)
        );
        assert_eq!(
            stable_id(&mut ids, &mut next, &9u64, WorkspaceId),
            WorkspaceId(2)
        );
    }

    #[test]
    fn identity_keeps_a_live_handles_id() {
        let mut ids = HashMap::new();
        let mut next = 0;
        let first = stable_id(&mut ids, &mut next, &7u64, WorkspaceId);
        assert_eq!(stable_id(&mut ids, &mut next, &7u64, WorkspaceId), first);
    }

    #[test]
    fn identity_never_reuses_a_dead_handles_id() {
        let mut ids = HashMap::new();
        let mut next = 0;
        let dead = stable_id(&mut ids, &mut next, &7u64, WorkspaceId);
        ids.remove(&7u64);
        let live = stable_id(&mut ids, &mut next, &9u64, WorkspaceId);
        assert_ne!(dead, live);
        assert_eq!(live, WorkspaceId(2));
    }

    #[test]
    fn plain_output_carries_the_reported_facts() {
        let output = plain_output(
            OutputId(3),
            Some(OutputFacts {
                name: Some("DP-1".to_owned()),
                logical_size: Some((2560, 1440)),
                scale: 2,
            }),
        );
        assert_eq!(output, monitor(3, Some("DP-1"), Some((2560, 1440)), 2));
    }

    #[test]
    fn plain_output_defaults_an_undescribed_monitor() {
        // sctk reports no info until the compositor describes the output;
        // the monitor keeps its id as an unnamed, unreported-size, scale-1
        // entry (the default every scale read fell back to).
        assert_eq!(plain_output(OutputId(1), None), monitor(1, None, None, 1));
    }

    #[test]
    fn output_label_names_a_named_monitor() {
        let outputs = vec![monitor(1, Some("DP-1"), Some((2560, 1440)), 2)];
        assert_eq!(output_label(&outputs, OutputId(1)), "DP-1");
    }

    #[test]
    fn output_label_numbers_an_unnamed_monitor() {
        let outputs = vec![monitor(2, None, None, 1)];
        assert_eq!(output_label(&outputs, OutputId(2)), "output 2");
    }

    #[test]
    fn output_label_marks_an_unknown_id() {
        assert_eq!(output_label(&[], OutputId(4)), "?");
    }

    #[test]
    fn format_names_every_monitor_once() {
        let text = format_snapshot(&sample_snapshot());
        assert!(
            text.contains("outputs: 1 DP-1 2560x1440 scale 2, 2 HDMI-A-1 1920x1080 scale 1\n"),
            "got {text:?}"
        );
    }

    #[test]
    fn format_marks_an_unreported_monitor_size() {
        let mut snapshot = sample_snapshot();
        snapshot.outputs = vec![monitor(2, Some("HDMI-A-1"), None, 1)];
        let text = format_snapshot(&snapshot);
        assert!(
            text.contains("outputs: 2 HDMI-A-1 ?x? scale 1\n"),
            "got {text:?}"
        );
    }

    #[test]
    fn format_reports_no_monitors() {
        let text = format_snapshot(&Snapshot::default());
        assert!(text.contains("outputs: none\n"), "got {text:?}");
    }

    #[test]
    fn format_suffixes_a_toplevel_with_the_monitors_it_is_on() {
        let text = format_snapshot(&sample_snapshot());
        assert!(
            text.contains(
                "toplevel 1: \"First\" app_id \"org.example.a\" state (minimized, sticky) \
                 workspaces (1, 2) outputs (DP-1, HDMI-A-1)\n"
            ),
            "got {text:?}"
        );
        assert!(
            text.contains(
                "toplevel 2: \"Second\" app_id \"org.example.b\" state (activated) \
                 workspaces (2) outputs (HDMI-A-1)\n"
            ),
            "got {text:?}"
        );
    }

    #[test]
    fn format_omits_the_monitors_of_an_unattributed_toplevel() {
        let mut snapshot = sample_snapshot();
        snapshot.toplevels[0].outputs = HashSet::new();
        snapshot.toplevels[1].outputs = HashSet::new();
        let text = format_snapshot(&snapshot);
        assert!(
            !text.contains("outputs ()"),
            "an empty monitor set prints no suffix: {text:?}"
        );
        assert!(
            text.contains("workspaces (2)\n"),
            "the workspaces set still ends the line: {text:?}"
        );
    }

    fn sample_snapshot() -> Snapshot {
        Snapshot {
            toplevels: vec![
                Toplevel {
                    handle: Handle(2),
                    title: "Second".into(),
                    app_id: "org.example.b".into(),
                    state: crate::switcher::State::ACTIVATED,
                    workspaces: HashSet::from([WorkspaceId(2)]),
                    outputs: HashSet::from([OutputId(2)]),
                    last_activated: 0,
                },
                Toplevel {
                    handle: Handle(1),
                    title: "First".into(),
                    app_id: "org.example.a".into(),
                    state: crate::switcher::State::MINIMIZED.union(crate::switcher::State::STICKY),
                    workspaces: HashSet::from([WorkspaceId(1), WorkspaceId(2)]),
                    outputs: HashSet::from([OutputId(2), OutputId(1)]),
                    last_activated: 0,
                },
            ],
            workspaces: vec![
                Workspace {
                    id: WorkspaceId(2),
                    name: "Work".into(),
                    coordinates: vec![1, 0],
                    outputs: HashSet::from([OutputId(2)]),
                },
                Workspace {
                    id: WorkspaceId(1),
                    name: "Home".into(),
                    coordinates: vec![0, 0],
                    outputs: HashSet::from([OutputId(1), OutputId(2)]),
                },
            ],
            visible: vec![WorkspaceId(2)],
            outputs: vec![
                monitor(1, Some("DP-1"), Some((2560, 1440)), 2),
                monitor(2, Some("HDMI-A-1"), Some((1920, 1080)), 1),
            ],
        }
    }

    #[test]
    fn format_renders_active_workspace_toplevels_and_flags() {
        let text = format_snapshot(&sample_snapshot());
        assert_eq!(
            text,
            concat!(
                "active workspace: 2 (Work) on HDMI-A-1\n",
                "outputs: 1 DP-1 2560x1440 scale 2, 2 HDMI-A-1 1920x1080 scale 1\n",
                "workspace 1: Home on DP-1+HDMI-A-1\n",
                "workspace 2: Work on HDMI-A-1\n",
                "toplevel 1: \"First\" app_id \"org.example.a\" state (minimized, sticky) workspaces (1, 2) outputs (DP-1, HDMI-A-1)\n",
                "toplevel 2: \"Second\" app_id \"org.example.b\" state (activated) workspaces (2) outputs (HDMI-A-1)\n",
            )
        );
    }

    #[test]
    fn format_names_every_visible_workspace() {
        // One active workspace per output: both are named, in compositor
        // order, so a multi-monitor listing shows what counts as "here".
        let mut snapshot = sample_snapshot();
        snapshot.visible = vec![WorkspaceId(2), WorkspaceId(1)];
        let text = format_snapshot(&snapshot);
        assert!(
            text.starts_with(
                "active workspaces: 2 (Work) on HDMI-A-1, 1 (Home) on DP-1+HDMI-A-1\n"
            ),
            "got {text:?}"
        );
    }

    #[test]
    fn format_leaves_an_unmonitored_active_workspace_unsuffixed() {
        let mut snapshot = sample_snapshot();
        snapshot.workspaces[0].outputs.clear();
        let text = format_snapshot(&snapshot);
        assert!(
            text.starts_with("active workspace: 2 (Work)\n"),
            "got {text:?}"
        );
    }

    #[test]
    fn format_leaves_an_unmonitored_workspace_line_unsuffixed() {
        let mut snapshot = sample_snapshot();
        snapshot.workspaces[1].outputs.clear();
        let text = format_snapshot(&snapshot);
        assert!(text.contains("\nworkspace 1: Home\n"), "got {text:?}");
    }

    #[test]
    fn format_reports_no_active_workspace() {
        let text = format_snapshot(&Snapshot::default());
        assert_eq!(text, "active workspace: none\noutputs: none\n");
    }

    #[test]
    fn display_choice_keeps_the_monitor_the_compositor_named() {
        assert_eq!(
            choose_display(Some(OutputId(2)), Some(OutputId(1))),
            DisplayChoice::Entered(OutputId(2))
        );
    }

    #[test]
    fn display_choice_falls_back_to_the_first_monitor() {
        assert_eq!(
            choose_display(None, Some(OutputId(1))),
            DisplayChoice::First(OutputId(1))
        );
    }

    #[test]
    fn display_choice_reports_no_monitors() {
        assert_eq!(choose_display(None, None), DisplayChoice::NoOutputs);
    }

    #[test]
    fn a_display_choice_names_its_monitor() {
        // What the daemon resolves the workspace against (display-workspace,
        // 2026-11-29): the monitor the choice carries, entered or fallback.
        assert_eq!(
            DisplayChoice::Entered(OutputId(2)).output(),
            Some(OutputId(2))
        );
        assert_eq!(
            DisplayChoice::First(OutputId(1)).output(),
            Some(OutputId(1))
        );
        assert_eq!(DisplayChoice::NoOutputs.output(), None);
    }

    #[test]
    fn display_choice_logs_the_entered_monitor() {
        let outputs = vec![monitor(1, Some("DP-1"), Some((2560, 1440)), 2)];
        assert_eq!(
            DisplayChoice::Entered(OutputId(1)).log_line(&outputs, WindowScope::EveryDisplay),
            "overlay on DP-1 (enter), windows: all displays"
        );
    }

    #[test]
    fn display_choice_logs_an_entered_monitor_the_snapshot_does_not_carry() {
        // The surface is on a monitor the snapshot does not name: the
        // enter still wins, and the label falls to `output_label`'s `?`.
        assert_eq!(
            DisplayChoice::Entered(OutputId(9)).log_line(&[], WindowScope::EveryDisplay),
            "overlay on ? (enter), windows: all displays"
        );
    }

    #[test]
    fn display_choice_logs_the_first_monitor_when_enter_never_comes() {
        let outputs = vec![monitor(1, None, None, 1)];
        assert_eq!(
            DisplayChoice::First(OutputId(1)).log_line(&outputs, WindowScope::EveryDisplay),
            "overlay on output 1 (fallback: no enter within 50 ms), windows: all displays"
        );
    }

    #[test]
    fn display_choice_logs_this_display_on_every_form() {
        // The narrowed word rides every form the same way: the open line
        // names the scope a multi-monitor report turns on (display-scope,
        // 2026-11-29).
        let outputs = vec![monitor(1, Some("DP-1"), Some((2560, 1440)), 2)];
        assert_eq!(
            DisplayChoice::Entered(OutputId(1)).log_line(&outputs, WindowScope::ThisDisplay),
            "overlay on DP-1 (enter), windows: this display"
        );
        assert_eq!(
            DisplayChoice::First(OutputId(1)).log_line(&outputs, WindowScope::ThisDisplay),
            "overlay on DP-1 (fallback: no enter within 50 ms), windows: this display"
        );
        assert_eq!(
            DisplayChoice::NoOutputs.log_line(&[], WindowScope::ThisDisplay),
            "overlay on unknown monitor (fallback: no outputs), windows: this display"
        );
    }

    #[test]
    fn display_choice_logs_no_monitors() {
        assert_eq!(
            DisplayChoice::NoOutputs.log_line(&[], WindowScope::EveryDisplay),
            "overlay on unknown monitor (fallback: no outputs), windows: all displays"
        );
    }

    #[test]
    fn display_choice_waits_fifty_milliseconds_for_enter() {
        // The line above pins the figure too; this names the bound the
        // wait loop enforces (a spec decision, changed only by the owner).
        assert_eq!(ENTER_WAIT, Duration::from_millis(50));
    }

    #[test]
    fn render_scale_floors_at_two() {
        // The floor is `max(2, output scale)`: the 12-px era's whole-pixel
        // requirement, kept unchanged pending the scale-1 hardware pass.
        assert_eq!(render_scale_from(1), 2);
        assert_eq!(render_scale_from(0), 2);
        assert_eq!(render_scale_from(-1), 2);
    }

    #[test]
    fn render_scale_keeps_a_hidpi_outputs_scale() {
        assert_eq!(render_scale_from(3), 3);
    }

    #[test]
    fn logical_width_takes_a_positive_reported_width() {
        assert_eq!(logical_width_from(Some((2560, 1440))), Some(2560));
    }

    #[test]
    fn logical_width_reports_none_without_a_usable_width() {
        assert_eq!(logical_width_from(None), None);
        assert_eq!(logical_width_from(Some((0, 1080))), None);
        assert_eq!(logical_width_from(Some((-1920, 1080))), None);
    }

    // --- the glass requests (cosmic-glass G4, G5) ---------------------------

    use GlassRequest::{Blur, DestroyCorners, DestroyEffect, GetCorners, GetEffect, Radius};

    #[test]
    fn the_whole_life_of_a_frosted_overlay_asks_in_order_and_tears_down() {
        // The recorded list, the fake the real overlay's proxies stand in
        // for: the first update asks for both objects once, the whole card
        // as its blur region and its radius on four corners; a same-sized
        // redraw asks nothing; a resize re-sends the region and the radius;
        // a radius change alone re-sends the radius; the drop destroys the
        // corner object, then the effect object.
        //
        // The card is 316 × 584 logical px and the numbers are its own:
        // the region is surface-local and the radius "given in logical
        // space", both apart from whatever render scale the buffer has.
        let mut plan = GlassPlan::default();
        let mut log = Vec::new();
        log.extend(plan.update(true, 316, 584, 12));
        log.extend(plan.update(true, 316, 584, 12));
        log.extend(plan.update(true, 316, 420, 12));
        log.extend(plan.update(true, 316, 420, 8));
        log.extend(plan.teardown());
        assert_eq!(
            log,
            vec![
                GetEffect,
                Blur {
                    width: 316,
                    height: 584,
                },
                GetCorners,
                Radius { corners: [12; 4] },
                Blur {
                    width: 316,
                    height: 420,
                },
                Radius { corners: [12; 4] },
                Radius { corners: [8; 4] },
                DestroyCorners,
                DestroyEffect,
            ]
        );
        assert!(plan.teardown().is_empty(), "each object is destroyed once");
    }

    #[test]
    fn a_solid_card_asks_nothing_and_destroys_nothing() {
        let mut plan = GlassPlan::default();
        assert!(plan.update(false, 316, 584, 12).is_empty());
        assert!(plan.update(false, 500, 584, 8).is_empty());
        assert!(plan.teardown().is_empty(), "nothing was created");
    }

    #[test]
    fn a_card_that_starts_solid_and_later_frosts_is_asked_for_in_order() {
        // A decision that lands after the first update still asks for both
        // objects before any region or radius.
        let mut plan = GlassPlan::default();
        assert!(plan.update(false, 316, 584, 12).is_empty());
        assert_eq!(
            plan.update(true, 316, 584, 12),
            vec![
                GetEffect,
                Blur {
                    width: 316,
                    height: 584,
                },
                GetCorners,
                Radius { corners: [12; 4] },
            ]
        );
    }

    #[test]
    fn a_radius_past_the_protocol_s_bound_is_clamped() {
        // The layer protocol raises `radius_too_large`, a protocol error
        // that would end the session, when a value exceeds half its
        // dimension: a 12 px radius on a 20 px wide card is sent as 10.
        let mut plan = GlassPlan::default();
        assert_eq!(
            plan.update(true, 20, 40, 12),
            vec![
                GetEffect,
                Blur {
                    width: 20,
                    height: 40,
                },
                GetCorners,
                Radius { corners: [10; 4] },
            ]
        );
    }

    #[test]
    fn the_blur_bit_is_read_from_known_and_unknown_capability_flags() {
        use blur_manager::Capability;
        assert!(!blur_capable(WEnum::Value(Capability::empty())));
        assert!(blur_capable(WEnum::Value(Capability::Blur)));
        // A newer compositor's extra bit makes the value unknown to this
        // binding; the blur bit still counts.
        assert!(blur_capable(WEnum::Unknown(1)));
        assert!(blur_capable(WEnum::Unknown(0x81)));
        assert!(!blur_capable(WEnum::Unknown(0x80)));
        assert!(!blur_capable(WEnum::Unknown(0)));
    }

    #[test]
    fn glass_support_needs_the_manager_its_bit_and_the_corner_manager() {
        for (blur, capable, corners) in [
            (false, false, false),
            (false, false, true),
            (false, true, false),
            (false, true, true),
            (true, false, false),
            (true, false, true),
            (true, true, false),
            (true, true, true),
        ] {
            assert_eq!(
                glass_support_from(blur, capable, corners),
                GlassSupport {
                    blur,
                    corners,
                    capability: blur && capable,
                },
                "blur {blur} capable {capable} corners {corners}"
            );
        }
        // Only one combination is the frosted card's.
        assert_eq!(
            glass_support_from(true, true, true),
            GlassSupport {
                blur: true,
                corners: true,
                capability: true,
            }
        );
    }

    // --- the hand-written binding against the XML ---------------------------

    use ArgumentType::{Int, NewId, Object, Uint};
    use cctk::wayland_client::backend::protocol::{AllowNull, ArgumentType, Interface};
    use corner_radius::{
        CORNER_RADIUS_LAYER_INTERFACE, CORNER_RADIUS_MANAGER_INTERFACE,
        CORNER_RADIUS_TOPLEVEL_INTERFACE, CosmicCornerRadiusLayerV1, CosmicCornerRadiusManagerV1,
    };

    /// One interface as the XML states it: its name, its version, and
    /// each request by name, destructor flag and argument types in
    /// order.
    struct XmlInterface {
        name: &'static str,
        version: u32,
        requests: &'static [(&'static str, bool, &'static [ArgumentType])],
    }

    /// Compares a hand-written table with the XML's values.
    fn assert_follows_the_xml(interface: &Interface, xml: &XmlInterface) {
        assert_eq!(interface.name, xml.name);
        assert_eq!(interface.version, xml.version);
        assert!(interface.events.is_empty(), "{} has no events", xml.name);
        let described: Vec<_> = interface
            .requests
            .iter()
            .map(|request| (request.name, request.is_destructor, request.signature))
            .collect();
        let quoted: Vec<_> = xml
            .requests
            .iter()
            .map(|(name, destructor, signature)| (*name, *destructor, *signature))
            .collect();
        assert_eq!(described, quoted, "{} requests", xml.name);
    }

    /// `cosmic_corner_radius_manager_v1` as cosmic-protocols `main`
    /// states it (`unstable/cosmic-corner-radius-unstable-v1.xml`):
    /// version 2, four requests, the first a destructor.
    const XML_MANAGER: XmlInterface = XmlInterface {
        name: "cosmic_corner_radius_manager_v1",
        version: 2,
        requests: &[
            ("destroy", true, &[]),
            ("get_corner_radius", false, &[NewId, Object(AllowNull::No)]),
            (
                "get_corner_radius_surface",
                false,
                &[NewId, Object(AllowNull::No)],
            ),
            (
                "get_corner_radius_layer",
                false,
                &[NewId, Object(AllowNull::No)],
            ),
        ],
    };

    /// `cosmic_corner_radius_layer_v1` as the same XML states it:
    /// version 1, five requests, the first a destructor.
    const XML_LAYER: XmlInterface = XmlInterface {
        name: "cosmic_corner_radius_layer_v1",
        version: 1,
        requests: &[
            ("destroy", true, &[]),
            ("set_radius", false, &[Uint, Uint, Uint, Uint]),
            ("unset_radius", false, &[]),
            ("set_padding", false, &[Int, Int, Int, Int]),
            ("unset_padding", false, &[]),
        ],
    };

    /// The XML's third interface, the toplevel object: Airlock never
    /// creates one, but the manager's first two constructors do.
    const XML_TOPLEVEL: XmlInterface = XmlInterface {
        name: "cosmic_corner_radius_toplevel_v1",
        version: 1,
        requests: &[
            ("destroy", true, &[]),
            ("set_radius", false, &[Uint, Uint, Uint, Uint]),
            ("unset_radius", false, &[]),
        ],
    };

    #[test]
    fn the_manager_interface_follows_the_xml() {
        assert_follows_the_xml(&CORNER_RADIUS_MANAGER_INTERFACE, &XML_MANAGER);
    }

    #[test]
    fn the_layer_interface_follows_the_xml() {
        assert_follows_the_xml(&CORNER_RADIUS_LAYER_INTERFACE, &XML_LAYER);
    }

    #[test]
    fn the_toplevel_interface_follows_the_xml() {
        assert_follows_the_xml(&CORNER_RADIUS_TOPLEVEL_INTERFACE, &XML_TOPLEVEL);
    }

    #[test]
    fn the_manager_s_constructors_name_their_children_and_arguments() {
        // The XML gives each constructor a `new_id` of one interface for
        // one `object` argument of another; the table carries both, so
        // the backend creates the right object and checks the argument.
        let requests = CORNER_RADIUS_MANAGER_INTERFACE.requests;
        let children: Vec<_> = requests
            .iter()
            .map(|request| request.child_interface.map(|child| child.name))
            .collect();
        assert_eq!(
            children,
            [
                None,
                Some("cosmic_corner_radius_toplevel_v1"),
                Some("cosmic_corner_radius_toplevel_v1"),
                Some("cosmic_corner_radius_layer_v1"),
            ]
        );
        let arguments: Vec<Vec<&str>> = requests
            .iter()
            .map(|request| {
                request
                    .arg_interfaces
                    .iter()
                    .map(|interface| interface.name)
                    .collect()
            })
            .collect();
        assert_eq!(
            arguments,
            [
                vec![],
                vec!["xdg_toplevel"],
                vec!["xdg_surface"],
                vec!["zwlr_layer_surface_v1"],
            ]
        );
        let since: Vec<u32> = requests.iter().map(|request| request.since).collect();
        assert_eq!(
            since,
            [1, 1, 2, 2],
            "the two since-2 requests are version 2's"
        );
    }

    #[test]
    fn the_binding_s_proxies_expose_the_hand_written_tables() {
        assert_eq!(
            CosmicCornerRadiusManagerV1::interface().name,
            "cosmic_corner_radius_manager_v1"
        );
        assert_eq!(CosmicCornerRadiusManagerV1::interface().version, 2);
        assert_eq!(
            CosmicCornerRadiusLayerV1::interface().name,
            "cosmic_corner_radius_layer_v1"
        );
        assert_eq!(CosmicCornerRadiusLayerV1::interface().version, 1);
    }
}
