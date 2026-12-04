use crate::CursorShape;
use crate::XdgActivationTokenV1Wrapper;
use crate::foreign::ForeignToplevelHandle;
use crate::id;
use sctk::output::OutputInfo;
use wayland_client::{
    QueueHandle, WEnum,
    globals::GlobalList,
    protocol::{
        wl_compositor::WlCompositor,
        wl_output::WlOutput,
        wl_pointer::{self, ButtonState, WlPointer},
    },
};

use crate::xkb_keyboard::KeyEvent;

use crate::keyboard::ModifiersState;

use super::ExWlGlobalShellState;

use crate::id::Id;

use crate::utils::*;

use std::fmt::Debug;
use std::ops::Deref;
use std::path::PathBuf;

/// tell program what event happened during init
///
/// InitRequest will tell the program is inited, you can request to Bind other wayland-protocols
/// there, with return [InitRequest::RequestBind]
///
/// RequestBuffer request to get the wl-buffer, so you init a buffer_pool here. It return a
/// GlobalList and a QueueHandle. This will enough for bind a extra wayland-protocol, and also,
/// seat can be gotten directly from [WindowState]
///
/// RequestMessages store the DispatchMessage, you can know what happened during dispatch with this
/// event.
pub enum ExWlShellInitEvent<'a, T = ()> {
    /// the first event when start a new gui, program. you can return [InitRequest::None] or
    /// [InitRequest::RequestBind], then it will continue to the next request.
    /// Here only the above two [InitRequest] are acceptable.
    Start,
    /// After you return [InitRequest::RequestBind] in the [LayerShellEvent::InitRequest] stage, next
    /// event is [LayerShellEvent::BindProvide], you can use the GlobalList and QueueHandle to create
    /// new wayland objects.
    BindProvide(&'a GlobalList, &'a QueueHandle<ExWlGlobalShellState<T>>),
    /// After you return [InitRequest::RequestCompositor] in the init stage, next
    /// event is [LayerShellEvent::CompositorProvide], you can use the WlCompositor and QueueHandle to
    /// create new wayland objects.
    CompositorProvide(&'a WlCompositor, &'a QueueHandle<ExWlGlobalShellState<T>>),
}

/// the return data
/// Note: when event is RequestBuffer, you must return WlBuffer
/// Note: when receive InitRequest, you can request to bind extra wayland-protocols. this time you
/// can bind virtual-keyboard. you can take startcolorkeyboard as reference, or the simple.rs. Also,
/// it should can bind with text-input, but I am not fully understand about this, maybe someone
/// familiar with it can do
///
/// When send RequestExit, it will tell the event to finish.
///
/// Use `RequestSetCursor` with [`Cursor::Shape`] for standard shapes or [`Cursor::ThemeName`] for
/// an exact cursor name from the theme.
///
/// None means nothing will happened, no request, and no return data
#[derive(Debug, PartialEq, Eq)]
pub enum InitRequest {
    RequestBind,
    RequestCompositor,
    None,
}

/// A standard cursor shape or a named cursor from the current theme.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cursor {
    /// Use the [cursor-shape](https://wayland.app/protocols/cursor-shape-v1#wp_cursor_shape_device_v1:enum:shape) protocol, with the matching theme cursor as a fallback.
    Shape(CursorShape),
    /// Hide
    Hidden,
    /// Load a cursor by its exact Xcursor name, even when the cursor-shape protocol is available.
    ThemeName(String),
}

/// Describes the scroll along one axis within one `wl_pointer.frame`.
#[derive(Default, Debug, Clone, Copy, PartialEq)]
pub struct AxisScroll {
    /// The scroll distance in surface-local (logical) coordinates.
    pub absolute: f64,

    /// High-resolution wheel scroll, where each multiple of 120 is one logical step.
    ///
    /// Sent by compositors implementing `wl_pointer` version 8 or later. Zero for touchpads and
    /// other continuous sources.
    pub value120: i32,

    /// The scroll measured in steps.
    ///
    /// Only sent by compositors implementing `wl_pointer` versions 5 to 7; newer ones send
    /// [`AxisScroll::value120`] instead. Zero for touchpads and other continuous sources.
    pub discrete: i32,

    /// Whether the scroll direction is inverted (natural scrolling)
    /// `None` if compositor did not report direction
    pub relative_direction: Option<wl_pointer::AxisRelativeDirection>,

    /// The scroll was stopped.
    ///
    /// Always sent for [`wl_pointer::AxisSource::Finger`] when the fingers are lifted off the
    /// device. For wheel, wheel-tilt and continuous sources it may or may not be sent, depending
    /// on the hardware and compositor, so do not rely on it for those.
    pub stop: bool,
}

impl AxisScroll {
    /// Returns true if nothing happened on this axis.
    pub fn is_none(&self) -> bool {
        *self == Self::default()
    }
}

/// One logical scroll event: every axis event received between two `wl_pointer.frame` events.
#[derive(Default, Debug, Clone, Copy, PartialEq)]
pub(crate) struct AxisFrame {
    pub time: Option<u32>,
    pub horizontal: AxisScroll,
    pub vertical: AxisScroll,
    pub source: Option<wl_pointer::AxisSource>,
}

impl AxisFrame {
    /// Whether `event` is one of the axis events that make up a logical scroll event.
    pub fn is_axis_event(event: &wl_pointer::Event) -> bool {
        use wl_pointer::Event;
        matches!(
            event,
            Event::Axis { .. }
                | Event::AxisSource { .. }
                | Event::AxisStop { .. }
                | Event::AxisValue120 { .. }
                | Event::AxisDiscrete { .. }
                | Event::AxisRelativeDirection { .. }
        )
    }

    /// Folds an axis event into the frame. Other events are ignored.
    pub fn accumulate(&mut self, event: &wl_pointer::Event) {
        use wl_pointer::Event;
        let axis = match event {
            Event::Axis { axis, .. }
            | Event::AxisStop { axis, .. }
            | Event::AxisValue120 { axis, .. }
            | Event::AxisDiscrete { axis, .. }
            | Event::AxisRelativeDirection { axis, .. } => axis,
            Event::AxisSource { axis_source } => {
                match axis_source {
                    WEnum::Value(source) => self.source = Some(*source),
                    WEnum::Unknown(unknown) => {
                        log::warn!(target: "exwlshellev", "unknown pointer axis source: {unknown:x}");
                    }
                }
                return;
            }
            _ => return,
        };
        let scroll = match axis {
            WEnum::Value(wl_pointer::Axis::VerticalScroll) => &mut self.vertical,
            WEnum::Value(wl_pointer::Axis::HorizontalScroll) => &mut self.horizontal,
            _ => {
                log::warn!(target: "exwlshellev", "invalid pointer axis: {axis:?}");
                return;
            }
        };
        match event {
            Event::Axis { time, value, .. } => {
                scroll.absolute += value;
                self.time.get_or_insert(*time);
            }
            Event::AxisStop { time, .. } => {
                scroll.stop = true;
                self.time.get_or_insert(*time);
            }
            Event::AxisValue120 { value120, .. } => scroll.value120 += value120,
            Event::AxisDiscrete { discrete, .. } => scroll.discrete += discrete,
            Event::AxisRelativeDirection { direction, .. } => match direction {
                WEnum::Value(direction) => scroll.relative_direction = Some(*direction),
                WEnum::Unknown(unknown) => {
                    log::warn!(target: "exwlshellev", "unknown pointer axis direction: {unknown:x}");
                }
            },
            _ => unreachable!(),
        }
    }

    pub fn into_message(self) -> DispatchMessage {
        DispatchMessage::Axis {
            time: self.time,
            horizontal: self.horizontal,
            vertical: self.vertical,
            source: self.source,
        }
    }
}

/// A touchpad gesture reported by `zwp_pointer_gestures_v1`.
///
/// Times are compositor timestamps in milliseconds, and distances are in surface-local
/// (logical) coordinates. Each gesture begins before it sends updates or ends.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PointerGesture {
    /// Fingers were put down and held without moving, e.g. to stop kinetic scrolling.
    HoldBegin { time: u32, fingers: u32 },
    /// Fingers started moving together.
    SwipeBegin { time: u32, fingers: u32 },
    /// The fingers moved by (`dx`, `dy`) since the previous event.
    SwipeUpdate { time: u32, dx: f64, dy: f64 },
    /// The fingers were lifted, or the compositor `cancelled` the swipe.
    SwipeEnd { time: u32, cancelled: bool },
    /// Fingers started moving towards or away from each other, or rotating.
    PinchBegin { time: u32, fingers: u32 },
    /// The center of the fingers moved by (`dx`, `dy`) since the previous event. `scale` is
    /// the distance between the fingers relative to the start of the gesture. `rotation` is the
    /// clockwise angle in degrees since the previous event.
    PinchUpdate {
        time: u32,
        dx: f64,
        dy: f64,
        scale: f64,
        rotation: f64,
    },
    /// The fingers were lifted, or the compositor `cancelled` the pinch.
    PinchEnd { time: u32, cancelled: bool },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Ime {
    /// Notifies when the IME was enabled.
    ///
    /// After getting this event you could receive [`Preedit`][Self::Preedit] and
    /// [`Commit`][Self::Commit] events. You should also start performing IME related requests
    Enabled,

    /// Notifies when a new composing text should be set at the cursor position.
    ///
    /// The value represents a pair of the preedit string and the cursor begin position and end
    /// position. When it's `None`, the cursor should be hidden. When `String` is an empty string
    /// this indicates that preedit was cleared.
    ///
    /// The cursor position is byte-wise indexed.
    Preedit(String, Option<CursorPosition>),

    /// Notifies when text should be inserted into the editor widget.
    ///
    /// Right before this event winit will send empty [`Self::Preedit`] event.
    Commit(String),

    /// Notifies when the IME was disabled.
    ///
    /// After receiving this event you won't get any more [`Preedit`][Self::Preedit] or
    /// [`Commit`][Self::Commit] events until the next [`Enabled`][Self::Enabled] event. You should
    /// also stop issuing IME related requests and clear
    /// pending preedit text.
    Disabled,
}

#[derive(Debug, Clone)]
pub enum QueuedMessage {
    Targeted(id::Id, DispatchMessage),
    Broadcast(DispatchMessage),
}

#[derive(Debug, Clone)]
pub(crate) enum DispatchMessage {
    NewDisplay(WlOutput),
    OutputAdded(ExWlOutputInfo),
    OutputUpdated(ExWlOutputInfo),
    OutputRemoved(ExWlOutputInfo),

    NewActivationToken(XdgActivationTokenV1Wrapper),
    ForeignParentDestroyed,
    ToplevelExported(ForeignToplevelHandle),
    MouseButton {
        pointer: WlPointer,
        state: WEnum<ButtonState>,
        serial: u32,
        button: u32,
        time: u32,
    },
    MouseLeave(WlPointer),
    MouseEnter {
        pointer: WlPointer,
        serial: u32,
        surface_x: f64,
        surface_y: f64,
    },
    MouseMotion {
        pointer: WlPointer,
        time: u32,
        surface_x: f64,
        surface_y: f64,
    },
    Axis {
        time: Option<u32>,
        horizontal: AxisScroll,
        vertical: AxisScroll,
        source: Option<wl_pointer::AxisSource>,
    },
    TouchDown {
        serial: u32,
        time: u32,
        id: i32,
        x: f64,
        y: f64,
    },
    TouchUp {
        serial: u32,
        time: u32,
        id: i32,
        x: f64,
        y: f64,
    },
    TouchMotion {
        time: u32,
        id: i32,
        x: f64,
        y: f64,
    },
    TouchCancel {
        id: i32,
        x: f64,
        y: f64,
    },
    PointerGesture(PointerGesture),
    DragEnter {
        surface_x: f64,
        surface_y: f64,
    },
    DragMotion {
        surface_x: f64,
        surface_y: f64,
    },
    DragLeave,
    FileHovered(PathBuf),
    FilesHoveredLeft,
    FileDropped(PathBuf),

    ModifiersChanged(ModifiersState),
    Focused(Id),
    Unfocus,
    KeyboardInput {
        event: KeyEvent,

        /// If `true`, the event was generated synthetically by winit
        /// in one of the following circumstances:
        ///
        /// * Synthetic key press events are generated for all keys pressed when a window gains
        ///   focus. Likewise, synthetic key release events are generated for all keys pressed when
        ///   a window goes out of focus. ***Currently, this is only functional on X11 and
        ///   Windows***
        ///
        /// Otherwise, this value is always `false`.
        is_synthetic: bool,
    },
    PreferredScale {
        scale_u32: u32,
        scale_float: f64,
    },
    OutputChanged(Option<WlOutput>),
    Locked,
    LockFinished,
    Ime(Ime),
    ToplevelStateChanged(ToplevelState),
}

/// This tell the DispatchMessage by dispatch
#[derive(Debug, Clone)]
pub enum ExWlShellEvent {
    /// forward the event of wayland-mouse
    MouseButton {
        pointer: WlPointer,
        state: WEnum<ButtonState>,
        serial: u32,
        button: u32,
        time: u32,
    },
    /// Mouse leave the surface
    MouseLeave(WlPointer),
    /// forward the event of wayland-mouse
    MouseEnter {
        pointer: WlPointer,
        serial: u32,
        surface_x: f64,
        surface_y: f64,
    },
    /// forward the event of wayland-mouse
    MouseMotion {
        pointer: WlPointer,
        time: u32,
        surface_x: f64,
        surface_y: f64,
    },
    /// One logical scroll event: every axis event the compositor sent within one
    /// `wl_pointer.frame` (or a single event on `wl_pointer` older than version 5).
    Axis {
        time: Option<u32>,
        horizontal: AxisScroll,
        vertical: AxisScroll,
        source: Option<wl_pointer::AxisSource>,
    },
    /// forward the event of wayland-touch
    TouchDown {
        serial: u32,
        time: u32,
        id: i32,
        x: f64,
        y: f64,
    },
    /// forward the event of wayland-touch
    TouchUp {
        serial: u32,
        time: u32,
        id: i32,
        x: f64,
        y: f64,
    },
    /// forward the event of wayland-touch
    TouchMotion {
        time: u32,
        id: i32,
        x: f64,
        y: f64,
    },
    /// TouchEvent is cancelled
    TouchCancel {
        id: i32,
        x: f64,
        y: f64,
    },
    /// A touchpad gesture on the surface.
    PointerGesture(PointerGesture),
    DragEnter {
        surface_x: f64,
        surface_y: f64,
    },
    DragMotion {
        surface_x: f64,
        surface_y: f64,
    },
    DragLeave,
    FileHovered(PathBuf),
    FilesHoveredLeft,
    FileDropped(PathBuf),
    Focused(Id),
    Unfocus,
    /// Keyboard ModifiersChanged.
    ModifiersChanged(ModifiersState),
    /// Keyboard Event about input.
    KeyboardInput {
        event: KeyEvent,

        /// If `true`, the event was generated synthetically by winit
        /// in one of the following circumstances:
        ///
        /// * Synthetic key press events are generated for all keys pressed when a window gains
        ///   focus. Likewise, synthetic key release events are generated for all keys pressed when
        ///   a window goes out of focus. ***Currently, this is only functional on X11 and
        ///   Windows***
        ///
        /// Otherwise, this value is always `false`.
        is_synthetic: bool,
    },
    /// fractal scale handle
    PreferredScale {
        scale_u32: u32,
        scale_float: f64,
    },
    Ime(Ime),
    /// surface entered output, or left the one it was on
    OutputChanged(Option<WlOutput>),

    /// close a window
    Closed,
    /// The compositor changed the state of an xdg toplevel window.
    ToplevelStateChanged(ToplevelState),

    NewActivationToken(XdgActivationTokenV1Wrapper),

    /// Foreign parent set with xdg-foreign is gone.
    ForeignParentDestroyed,
    /// The compositor sent the xdg-foreign handle of this window.
    ToplevelExported(ForeignToplevelHandle),
}

/// A wrapper of [OutputInfo], also provide a [WlOutput]
#[derive(Debug, Clone)]
pub struct ExWlOutputInfo {
    pub output: WlOutput,
    pub info: OutputInfo,
}

impl Deref for ExWlOutputInfo {
    type Target = OutputInfo;
    fn deref(&self) -> &Self::Target {
        &self.info
    }
}

impl ExWlOutputInfo {
    pub fn wl_output(&self) -> WlOutput {
        self.output.clone()
    }
}

/// This is the event without a target, it should be received by all targets
#[derive(Debug, Clone)]
pub enum ExWlShellBroadcast {
    /// monitor was connected
    OutputAdded(ExWlOutputInfo),
    /// monitor mode, scale, name or position changed
    OutputUpdated(ExWlOutputInfo),
    /// monitor was disconnected
    OutputRemoved(ExWlOutputInfo),
    Locked,
    LockDenied,
    LockFinished,
}

impl From<DispatchMessage> for ExWlShellBroadcast {
    fn from(value: DispatchMessage) -> Self {
        match value {
            DispatchMessage::NewDisplay(_) => {
                unreachable!("NewDisplay is handled before conversion")
            }
            DispatchMessage::Locked => Self::Locked,
            DispatchMessage::LockFinished => Self::LockFinished,
            DispatchMessage::OutputAdded(info) => Self::OutputAdded(info),
            DispatchMessage::OutputUpdated(info) => Self::OutputUpdated(info),
            DispatchMessage::OutputRemoved(info) => Self::OutputRemoved(info),
            _ => unreachable!("should be handled in ExWlShellEvent"),
        }
    }
}
impl From<DispatchMessage> for ExWlShellEvent {
    fn from(val: DispatchMessage) -> Self {
        match val {
            DispatchMessage::NewDisplay(_) => {
                unreachable!("NewDisplay is handled before conversion")
            }

            DispatchMessage::MouseButton {
                state,
                serial,
                button,
                time,
                pointer,
            } => ExWlShellEvent::MouseButton {
                state,
                serial,
                button,
                time,
                pointer,
            },
            DispatchMessage::MouseLeave(pointer) => ExWlShellEvent::MouseLeave(pointer),
            DispatchMessage::MouseEnter {
                pointer,
                serial,
                surface_x,
                surface_y,
            } => ExWlShellEvent::MouseEnter {
                pointer,
                serial,
                surface_x,
                surface_y,
            },
            DispatchMessage::MouseMotion {
                time,
                surface_x,
                surface_y,
                pointer,
            } => ExWlShellEvent::MouseMotion {
                time,
                surface_x,
                surface_y,
                pointer,
            },
            DispatchMessage::TouchDown {
                serial,
                time,
                id,
                x,
                y,
            } => ExWlShellEvent::TouchDown {
                serial,
                time,
                id,
                x,
                y,
            },
            DispatchMessage::TouchUp {
                serial,
                time,
                id,
                x,
                y,
            } => ExWlShellEvent::TouchUp {
                serial,
                time,
                id,
                x,
                y,
            },
            DispatchMessage::TouchMotion { time, id, x, y } => {
                ExWlShellEvent::TouchMotion { time, id, x, y }
            }
            DispatchMessage::TouchCancel { id, x, y } => ExWlShellEvent::TouchCancel { id, x, y },
            DispatchMessage::Axis {
                time,
                horizontal,
                vertical,
                source,
            } => ExWlShellEvent::Axis {
                time,
                horizontal,
                vertical,
                source,
            },
            DispatchMessage::PointerGesture(gesture) => ExWlShellEvent::PointerGesture(gesture),
            DispatchMessage::DragEnter {
                surface_x,
                surface_y,
            } => ExWlShellEvent::DragEnter {
                surface_x,
                surface_y,
            },
            DispatchMessage::DragMotion {
                surface_x,
                surface_y,
            } => ExWlShellEvent::DragMotion {
                surface_x,
                surface_y,
            },
            DispatchMessage::DragLeave => ExWlShellEvent::DragLeave,
            DispatchMessage::FileHovered(path) => ExWlShellEvent::FileHovered(path),
            DispatchMessage::FilesHoveredLeft => ExWlShellEvent::FilesHoveredLeft,
            DispatchMessage::FileDropped(path) => ExWlShellEvent::FileDropped(path),
            DispatchMessage::Focused(id) => ExWlShellEvent::Focused(id),
            DispatchMessage::Unfocus => ExWlShellEvent::Unfocus,
            DispatchMessage::ModifiersChanged(modifier) => {
                ExWlShellEvent::ModifiersChanged(modifier)
            }
            DispatchMessage::KeyboardInput {
                event,
                is_synthetic,
            } => ExWlShellEvent::KeyboardInput {
                event,
                is_synthetic,
            },
            DispatchMessage::PreferredScale {
                scale_u32,
                scale_float,
            } => ExWlShellEvent::PreferredScale {
                scale_u32,
                scale_float,
            },
            DispatchMessage::Ime(ime) => ExWlShellEvent::Ime(ime),
            DispatchMessage::OutputChanged(output) => ExWlShellEvent::OutputChanged(output),

            DispatchMessage::ToplevelStateChanged(state) => {
                ExWlShellEvent::ToplevelStateChanged(state)
            }

            DispatchMessage::NewActivationToken(token) => Self::NewActivationToken(token),
            DispatchMessage::ForeignParentDestroyed => Self::ForeignParentDestroyed,
            DispatchMessage::ToplevelExported(handle) => Self::ToplevelExported(handle),
            _ => unreachable!("should be broadcast event"),
        }
    }
}
