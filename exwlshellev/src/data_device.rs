use std::ffi::OsStr;
use std::fmt::{Debug, Formatter};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sctk::data_device_manager::{
    DataDeviceManagerState, ReadPipe, WritePipe,
    data_device::{DataDevice, DataDeviceHandler},
    data_offer::{DataOfferHandler, DragOffer},
    data_source::{DataSourceHandler, DragSource},
};
use wayland_client::{
    Connection, Proxy, QueueHandle,
    globals::GlobalList,
    protocol::{
        wl_buffer::WlBuffer, wl_data_device::WlDataDevice, wl_data_device_manager::DndAction,
        wl_data_source::WlDataSource, wl_seat::WlSeat, wl_shm::Format, wl_surface::WlSurface,
    },
};
use wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport;

use crate::events::{DispatchMessage, QueuedMessage};
use crate::{ExWlEventLoop, ExWlGlobalShellState, ExWlShellHandler, id};
use calloop::{LoopHandle, PostAction};

pub(crate) const URI_LIST_MIME: &str = "text/uri-list";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragAction {
    Copy,
    Move,
    Ask,
    None,
}

impl From<DndAction> for DragAction {
    fn from(action: DndAction) -> Self {
        if action.contains(DndAction::Move) {
            Self::Move
        } else if action.contains(DndAction::Copy) {
            Self::Copy
        } else if action.contains(DndAction::Ask) {
            Self::Ask
        } else {
            Self::None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragEnd {
    Dropped(DragAction),
    Cancelled,
}

#[derive(Clone)]
pub struct DragEndSink(Arc<dyn Fn(DragEnd) + Send + Sync>);

impl DragEndSink {
    pub fn callback<F>(deliver: F) -> Self
    where
        F: Fn(DragEnd) + Send + Sync + 'static,
    {
        Self(Arc::new(deliver))
    }

    pub fn deliver(&self, end: DragEnd) {
        (self.0)(end);
    }
}

impl Debug for DragEndSink {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str("DragEndSink")
    }
}

/// The image shown under the pointer while files are dragged to other clients.
///
/// `rgba` holds `pixel_width * pixel_height` straight-alpha RGBA pixels. The image is shown
/// at `logical_width` by `logical_height` surface units, with the pointer at
/// (`hotspot_x`, `hotspot_y`) in those units.
#[derive(Debug, Clone)]
pub struct DragIcon {
    pub rgba: Vec<u8>,
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub logical_width: u32,
    pub logical_height: u32,
    pub hotspot_x: i32,
    pub hotspot_y: i32,
}

#[derive(Debug)]
struct DragIconSurface {
    surface: WlSurface,
    buffer: WlBuffer,
    viewport: Option<WpViewport>,
}

impl DragIconSurface {
    fn destroy(self) {
        if let Some(viewport) = self.viewport {
            viewport.destroy();
        }
        self.surface.destroy();
        self.buffer.destroy();
    }
}

fn premultiplied_argb8888(rgba: &[u8]) -> Vec<u8> {
    rgba.as_chunks::<4>()
        .0
        .iter()
        .flat_map(|pixel| {
            let alpha = u16::from(pixel[3]);
            let premultiply = |channel: u8| ((u16::from(channel) * alpha + 127) / 255) as u8;
            [
                premultiply(pixel[2]),
                premultiply(pixel[1]),
                premultiply(pixel[0]),
                pixel[3],
            ]
        })
        .collect()
}

#[derive(Debug)]
struct OutgoingFileDrag {
    icon_surface: Option<DragIconSurface>,
    source: DragSource,
    paths: Vec<PathBuf>,
    uri_list: Vec<u8>,
    ended: DragEndSink,
    action: Option<DragAction>,
}

impl OutgoingFileDrag {
    fn end(self, drag_end: DragEnd) {
        if let Some(icon_surface) = self.icon_surface {
            icon_surface.destroy();
        }
        self.ended.deliver(drag_end);
    }
}

#[derive(Debug)]
pub(crate) struct FileDataDevice {
    manager: DataDeviceManagerState,
    device: DataDevice,
    hovered_drop_target: Option<id::Id>,
    outgoing_drag: Option<OutgoingFileDrag>,
}

impl FileDataDevice {
    pub(crate) fn bind<T: 'static>(
        globals: &GlobalList,
        queue_handle: &QueueHandle<ExWlGlobalShellState<T>>,
        seat: &WlSeat,
    ) -> Option<Self> {
        let manager = match DataDeviceManagerState::bind(globals, queue_handle) {
            Ok(manager) => manager,
            Err(error) => {
                log::warn!(target: "exwlshellev", "wl_data_device_manager is unavailable, drag and drop is disabled: {error}");
                return None;
            }
        };
        let device = manager.get_data_device(queue_handle, seat);
        Some(Self {
            manager,
            device,
            hovered_drop_target: None,
            outgoing_drag: None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OfferReadPurpose {
    Hover,
    Drop,
}

#[derive(Debug)]
pub(crate) struct PendingDropRead {
    pipe: ReadPipe,
    offer: DragOffer,
    target: id::Id,
    purpose: OfferReadPurpose,
}

impl PendingDropRead {
    pub(crate) fn register<T: 'static, W: ExWlShellHandler<T>>(
        self,
        loop_handle: &LoopHandle<'static, ExWlEventLoop<T, W>>,
    ) {
        let Self {
            pipe,
            offer,
            target,
            purpose,
        } = self;
        let unregistered_offer = offer.clone();
        let mut received = Vec::new();
        let registration = loop_handle.insert_source(pipe, move |(), pipe_file, event_loop| {
            let mut chunk = [0u8; 4096];
            match (&**pipe_file).read(&mut chunk) {
                Ok(0) => {
                    let paths = decode_uri_list(&received);
                    let messages = match purpose {
                        OfferReadPurpose::Hover => paths
                            .into_iter()
                            .map(DispatchMessage::FileHovered)
                            .collect::<Vec<_>>(),
                        OfferReadPurpose::Drop => {
                            finish_offer(&offer);
                            paths
                                .into_iter()
                                .map(DispatchMessage::FileDropped)
                                .collect()
                        }
                    };
                    event_loop.state.messages.extend(
                        messages
                            .into_iter()
                            .map(|message| QueuedMessage::Targeted(target, message)),
                    );
                    PostAction::Remove
                }
                Ok(count) => {
                    received.extend_from_slice(&chunk[..count]);
                    PostAction::Continue
                }
                Err(error)
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) =>
                {
                    PostAction::Continue
                }
                Err(error) => {
                    log::error!(target: "exwlshellev", "cannot read dragged files: {error}");
                    if purpose == OfferReadPurpose::Drop {
                        offer.destroy();
                    }
                    PostAction::Remove
                }
            }
        });
        if let Err(error) = registration {
            log::error!(target: "exwlshellev", "cannot watch dragged files: {}", error.error);
            if purpose == OfferReadPurpose::Drop {
                unregistered_offer.destroy();
            }
        }
    }
}

fn finish_offer(offer: &DragOffer) {
    if !offer.selected_action.is_empty() {
        offer.finish();
    }
    offer.destroy();
}

impl<T: 'static> ExWlGlobalShellState<T> {
    pub fn accept_file_drops(&mut self, id: id::Id) {
        let Some(shell) = self.shell_state_mut(id) else {
            log::error!(target: "exwlshellev", "surface: {id:?} does not exist");
            return;
        };
        shell.accepts_file_drops = true;
    }

    fn drag_icon_surface(&self, icon: &DragIcon) -> Option<DragIconSurface> {
        let pixel_count = icon.pixel_width as usize * icon.pixel_height as usize;
        if icon.rgba.len() != pixel_count * 4 || pixel_count == 0 {
            log::error!(target: "exwlshellev", "drag icon has {} bytes for {}x{} pixels", icon.rgba.len(), icon.pixel_width, icon.pixel_height);
            return None;
        }
        let argb = premultiplied_argb8888(&icon.rgba);
        let mut pixel_file = match tempfile::tempfile() {
            Ok(pixel_file) => pixel_file,
            Err(error) => {
                log::error!(target: "exwlshellev", "cannot create the drag icon buffer: {error}");
                return None;
            }
        };
        if let Err(error) = pixel_file.write_all(&argb) {
            log::error!(target: "exwlshellev", "cannot write the drag icon buffer: {error}");
            return None;
        }
        let queue_handle = &self.queue_handle;
        let pool = self
            .shm
            .create_pool(pixel_file.as_fd(), argb.len() as i32, queue_handle, ());
        let buffer = pool.create_buffer(
            0,
            icon.pixel_width as i32,
            icon.pixel_height as i32,
            icon.pixel_width as i32 * 4,
            Format::Argb8888,
            queue_handle,
            (),
        );
        pool.destroy();
        let surface = self.wl_compositor.create_surface(queue_handle, ());
        let viewport = self.viewporter.as_ref().map(|viewporter| {
            let viewport = viewporter.get_viewport(&surface, queue_handle, ());
            viewport.set_destination(icon.logical_width as i32, icon.logical_height as i32);
            viewport
        });
        if viewport.is_none() {
            let buffer_scale = (icon.pixel_width / icon.logical_width.max(1)).max(1);
            surface.set_buffer_scale(buffer_scale as i32);
        }
        if surface.version() >= 5 {
            surface.attach(Some(&buffer), 0, 0);
            surface.offset(-icon.hotspot_x, -icon.hotspot_y);
        } else {
            surface.attach(Some(&buffer), -icon.hotspot_x, -icon.hotspot_y);
        }
        surface.damage_buffer(0, 0, i32::MAX, i32::MAX);
        surface.commit();
        Some(DragIconSurface {
            surface,
            buffer,
            viewport,
        })
    }

    pub fn start_file_drag(
        &mut self,
        id: id::Id,
        paths: Vec<PathBuf>,
        icon: Option<DragIcon>,
        ended: DragEndSink,
    ) {
        let Some(surface) = self
            .shell_state(id)
            .map(|shell| shell.get_wlsurface().clone())
        else {
            log::error!(target: "exwlshellev", "surface: {id:?} does not exist");
            ended.deliver(DragEnd::Cancelled);
            return;
        };
        let Some(serial) = self.popup_grab_serial else {
            log::warn!(target: "exwlshellev", "no button press to start a drag from");
            ended.deliver(DragEnd::Cancelled);
            return;
        };
        let queue_handle = self.queue_handle.clone();
        let icon_surface = icon.and_then(|icon| self.drag_icon_surface(&icon));
        let Some(data_device) = self.data_device.as_mut() else {
            if let Some(icon_surface) = icon_surface {
                icon_surface.destroy();
            }
            ended.deliver(DragEnd::Cancelled);
            return;
        };
        if let Some(previous_drag) = data_device.outgoing_drag.take() {
            previous_drag.end(DragEnd::Cancelled);
        }
        let source = data_device.manager.create_drag_and_drop_source(
            &queue_handle,
            [URI_LIST_MIME],
            DndAction::Copy | DndAction::Move,
        );
        source.start_drag(
            &data_device.device,
            &surface,
            icon_surface
                .as_ref()
                .map(|icon_surface| &icon_surface.surface),
            serial,
        );
        data_device.outgoing_drag = Some(OutgoingFileDrag {
            icon_surface,
            source,
            uri_list: encode_uri_list(&paths),
            paths,
            ended,
            action: None,
        });
    }

    fn file_drop_target(&self, surface: &WlSurface) -> Option<id::Id> {
        self.shells
            .iter()
            .find(|shell| shell.get_wlsurface() == surface && shell.accepts_file_drops)
            .map(|shell| shell.id())
    }

    fn answer_drag_offer(&mut self, target: Option<id::Id>) -> Option<id::Id> {
        let data_device = self.data_device.as_mut()?;
        let offer = data_device.device.data().drag_offer();
        let accepted_target = offer.as_ref().and_then(|offer| {
            let offers_uri_list = offer.with_mime_types(|mime_types| {
                mime_types
                    .iter()
                    .any(|mime_type| mime_type == URI_LIST_MIME)
            });
            target.filter(|_| offers_uri_list)
        });
        if let Some(offer) = offer {
            match accepted_target {
                Some(_) => {
                    offer.accept_mime_type(offer.serial, Some(URI_LIST_MIME.to_string()));
                    offer.set_actions(DndAction::Copy | DndAction::Move, DndAction::Move);
                }
                None => {
                    offer.accept_mime_type(offer.serial, None);
                    offer.set_actions(DndAction::empty(), DndAction::empty());
                }
            }
        }
        data_device.hovered_drop_target = accepted_target;
        accepted_target
    }

    fn read_hovered_files(&mut self, target: id::Id) {
        let Some(data_device) = self.data_device.as_ref() else {
            return;
        };
        if let Some(outgoing_drag) = data_device.outgoing_drag.as_ref() {
            let own_paths = outgoing_drag.paths.clone();
            self.messages.extend(
                own_paths.into_iter().map(|path| {
                    QueuedMessage::Targeted(target, DispatchMessage::FileHovered(path))
                }),
            );
            return;
        }
        let Some(offer) = data_device.device.data().drag_offer() else {
            return;
        };
        match offer.receive(URI_LIST_MIME.to_string()) {
            Ok(pipe) => self.pending_drop_reads.push(PendingDropRead {
                pipe,
                offer,
                target,
                purpose: OfferReadPurpose::Hover,
            }),
            Err(error) => {
                log::error!(target: "exwlshellev", "cannot receive hovering files: {error}");
            }
        }
    }

    fn take_outgoing_drag(&mut self, source: &WlDataSource) -> Option<OutgoingFileDrag> {
        let data_device = self.data_device.as_mut()?;
        if data_device
            .outgoing_drag
            .as_ref()
            .is_some_and(|drag| drag.source.inner() == source)
        {
            data_device.outgoing_drag.take()
        } else {
            None
        }
    }
}

impl<T: 'static> DataDeviceHandler for ExWlGlobalShellState<T> {
    fn enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _data_device: &WlDataDevice,
        x: f64,
        y: f64,
        wl_surface: &WlSurface,
    ) {
        let target = self.file_drop_target(wl_surface);
        let Some(target) = self.answer_drag_offer(target) else {
            return;
        };
        self.read_hovered_files(target);
        self.messages.push(QueuedMessage::Targeted(
            target,
            DispatchMessage::DragEnter {
                surface_x: x,
                surface_y: y,
            },
        ));
    }

    fn leave(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _data_device: &WlDataDevice) {
        let Some(data_device) = self.data_device.as_mut() else {
            return;
        };
        if let Some(target) = data_device.hovered_drop_target.take() {
            self.messages.extend([
                QueuedMessage::Targeted(target, DispatchMessage::DragLeave),
                QueuedMessage::Targeted(target, DispatchMessage::FilesHoveredLeft),
            ]);
        }
    }

    fn motion(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _data_device: &WlDataDevice,
        x: f64,
        y: f64,
    ) {
        let Some(target) = self
            .data_device
            .as_ref()
            .and_then(|data_device| data_device.hovered_drop_target)
        else {
            return;
        };
        if let Some(target) = self.answer_drag_offer(Some(target)) {
            self.messages.push(QueuedMessage::Targeted(
                target,
                DispatchMessage::DragMotion {
                    surface_x: x,
                    surface_y: y,
                },
            ));
        }
    }

    fn selection(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _data_device: &WlDataDevice,
    ) {
    }

    fn drop_performed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _data_device: &WlDataDevice,
    ) {
        let Some(data_device) = self.data_device.as_ref() else {
            return;
        };
        let Some(offer) = data_device.device.data().drag_offer() else {
            return;
        };
        let Some(target) = data_device.hovered_drop_target else {
            offer.destroy();
            return;
        };
        if let Some(outgoing_drag) = data_device.outgoing_drag.as_ref() {
            let own_paths = outgoing_drag.paths.clone();
            finish_offer(&offer);
            self.messages.extend(
                own_paths.into_iter().map(|path| {
                    QueuedMessage::Targeted(target, DispatchMessage::FileDropped(path))
                }),
            );
            return;
        }
        match offer.receive(URI_LIST_MIME.to_string()) {
            Ok(pipe) => self.pending_drop_reads.push(PendingDropRead {
                pipe,
                offer,
                target,
                purpose: OfferReadPurpose::Drop,
            }),
            Err(error) => {
                log::error!(target: "exwlshellev", "cannot receive dropped files: {error}");
                offer.destroy();
            }
        }
    }
}

impl<T: 'static> DataOfferHandler for ExWlGlobalShellState<T> {
    fn source_actions(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _offer: &mut DragOffer,
        _actions: DndAction,
    ) {
    }

    fn selected_action(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _offer: &mut DragOffer,
        _actions: DndAction,
    ) {
    }
}

impl<T: 'static> DataSourceHandler for ExWlGlobalShellState<T> {
    fn accept_mime(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _source: &WlDataSource,
        _mime: Option<String>,
    ) {
    }

    fn send_request(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        source: &WlDataSource,
        mime: String,
        mut fd: WritePipe,
    ) {
        if mime != URI_LIST_MIME {
            return;
        }
        let Some(outgoing_drag) = self
            .data_device
            .as_ref()
            .and_then(|data_device| data_device.outgoing_drag.as_ref())
            .filter(|drag| drag.source.inner() == source)
        else {
            return;
        };
        if let Err(error) = fd.write_all(&outgoing_drag.uri_list)
            && error.kind() != ErrorKind::BrokenPipe
        {
            log::error!(target: "exwlshellev", "cannot send dragged files: {error}");
        }
    }

    fn cancelled(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, source: &WlDataSource) {
        if let Some(outgoing_drag) = self.take_outgoing_drag(source) {
            outgoing_drag.end(DragEnd::Cancelled);
        }
    }

    fn dnd_dropped(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _source: &WlDataSource) {
    }

    fn dnd_finished(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, source: &WlDataSource) {
        if let Some(outgoing_drag) = self.take_outgoing_drag(source) {
            let action = outgoing_drag.action.unwrap_or(DragAction::Copy);
            outgoing_drag.end(DragEnd::Dropped(action));
        }
    }

    fn action(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        source: &WlDataSource,
        action: DndAction,
    ) {
        if let Some(outgoing_drag) = self
            .data_device
            .as_mut()
            .and_then(|data_device| data_device.outgoing_drag.as_mut())
            .filter(|drag| drag.source.inner() == source)
        {
            outgoing_drag.action = Some(action.into());
        }
    }
}

fn is_kept_in_uri_path(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'.' | b'_' | b'~')
}

fn encode_file_uri(path: &Path) -> String {
    let mut uri = String::from("file://");
    for &byte in path.as_os_str().as_bytes() {
        if is_kept_in_uri_path(byte) {
            uri.push(char::from(byte));
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri
}

pub(crate) fn encode_uri_list(paths: &[PathBuf]) -> Vec<u8> {
    paths
        .iter()
        .filter_map(|path| match std::path::absolute(path) {
            Ok(absolute_path) => Some(encode_file_uri(&absolute_path)),
            Err(error) => {
                log::error!(target: "exwlshellev", "cannot drag {path:?}: {error}");
                None
            }
        })
        .collect::<Vec<_>>()
        .join("\r\n")
        .into_bytes()
}

fn hex_digit_value(digit: u8) -> Option<u8> {
    char::from(digit)
        .to_digit(16)
        .and_then(|value| u8::try_from(value).ok())
}

fn percent_decode(encoded: &[u8]) -> Vec<u8> {
    let mut decoded = Vec::with_capacity(encoded.len());
    let mut position = 0;
    while position < encoded.len() {
        let escaped_byte = match encoded.get(position..position + 3) {
            Some([b'%', high, low]) => hex_digit_value(*high)
                .zip(hex_digit_value(*low))
                .map(|(high_value, low_value)| high_value << 4 | low_value),
            _ => None,
        };
        match escaped_byte {
            Some(byte) => {
                decoded.push(byte);
                position += 3;
            }
            None => {
                decoded.push(encoded[position]);
                position += 1;
            }
        }
    }
    decoded
}

fn decode_file_uri(uri: &[u8]) -> Option<PathBuf> {
    const FILE_SCHEME: &[u8] = b"file://";
    const LOCALHOST: &[u8] = b"localhost";
    let scheme = uri.get(..FILE_SCHEME.len())?;
    if !scheme.eq_ignore_ascii_case(FILE_SCHEME) {
        return None;
    }
    let after_scheme = &uri[FILE_SCHEME.len()..];
    let encoded_path = match after_scheme.strip_prefix(LOCALHOST) {
        Some(after_host) if after_host.starts_with(b"/") => after_host,
        _ if after_scheme.starts_with(b"/") => after_scheme,
        _ => return None,
    };
    let decoded_path = percent_decode(encoded_path);
    Some(PathBuf::from(OsStr::from_bytes(&decoded_path)))
}

pub(crate) fn decode_uri_list(uri_list: &[u8]) -> Vec<PathBuf> {
    uri_list
        .split(|&byte| byte == b'\n')
        .map(|line| line.trim_ascii())
        .filter(|line| !line.is_empty() && !line.starts_with(b"#"))
        .filter_map(decode_file_uri)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_special_characters() {
        let paths = vec![
            PathBuf::from("/home/user/My Documents/report final.pdf"),
            PathBuf::from("/home/user/Bilder/çafé ünïcödé 日本.png"),
            PathBuf::from("/tmp/100% done #1?.txt"),
            PathBuf::from("/tmp/plain-name_v2.~tar.gz"),
        ];
        let encoded_list = encode_uri_list(&paths);
        assert_eq!(decode_uri_list(&encoded_list), paths);
    }

    #[test]
    fn round_trips_non_utf8_bytes() {
        let path = PathBuf::from(OsStr::from_bytes(b"/tmp/latin1-\xe9t\xe9"));
        let encoded_list = encode_uri_list(std::slice::from_ref(&path));
        assert_eq!(encoded_list, b"file:///tmp/latin1-%E9t%E9");
        assert_eq!(decode_uri_list(&encoded_list), vec![path]);
    }

    #[test]
    fn encodes_reserved_bytes_and_joins_with_crlf() {
        let encoded_list =
            encode_uri_list(&[PathBuf::from("/a b/%#?"), PathBuf::from("/keep/A-z_0.9~")]);
        assert_eq!(
            String::from_utf8(encoded_list).unwrap(),
            "file:///a%20b/%25%23%3F\r\nfile:///keep/A-z_0.9~"
        );
    }

    #[test]
    fn skips_comments_blank_lines_and_foreign_uris() {
        let uri_list = b"# comment\r\n\r\nfile:///one%20two\r\nhttps://example.com/file\r\nfile://localhost/three\r\nfile://otherhost/four\r\n  \r\nFILE:///five\n";
        assert_eq!(
            decode_uri_list(uri_list),
            vec![
                PathBuf::from("/one two"),
                PathBuf::from("/three"),
                PathBuf::from("/five"),
            ]
        );
    }

    #[test]
    fn keeps_malformed_escapes_literally() {
        assert_eq!(
            decode_uri_list(b"file:///50%zz%4"),
            vec![PathBuf::from("/50%zz%4")]
        );
    }

    #[test]
    fn maps_selected_action() {
        assert_eq!(DragAction::from(DndAction::Move), DragAction::Move);
        assert_eq!(DragAction::from(DndAction::Copy), DragAction::Copy);
        assert_eq!(DragAction::from(DndAction::Ask), DragAction::Ask);
        assert_eq!(DragAction::from(DndAction::empty()), DragAction::None);
    }
}
