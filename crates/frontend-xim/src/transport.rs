//! Self-contained X11 XIM 1.0 server transport built on `x11rb` + `xim` wire codecs.
//!
//! Replaces `xim::X11rbServer` / `xim::XimConnections` to eliminate upstream bugs:
//! - Pre-interned 16-atom `_XIM_DATA_0..15` ring with `PropMode::REPLACE`
//!   (no per-message `InternAtom` RTT, no 65,536-atom server leak, no `APPEND` collision).
//! - Safe wrapping/reusing `IdPool<T>` (no panic after 65,535 `CreateIc` calls).
//! - `StructureNotifyMask` on `client_win` + `DestroyNotify` cleanup (no dead-client leaks).
//! - `SelectionClear` detection + `XIM_SERVERS` root property cleanup on graceful exit.
//! - Unified format-8 and format-32 `_XIM_PROTOCOL` decoding for `SyncReply`,
//!   `PreeditStartReply`, and `Error`.
//! - 0-byte `ResetIcReply` when commit string is empty (no spurious 6-byte escape bytes).

use std::collections::HashMap;
use std::fmt;
use std::num::{NonZeroU16, NonZeroU32};

use x11rb::connection::Connection;
use x11rb::errors::{ConnectionError, ReplyError, ReplyOrIdError};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ClientMessageEvent, ConnectionExt as _, EventMask,
    KeyPressEvent, PropMode, SelectionNotifyEvent, SelectionRequestEvent, Window, WindowClass,
    CLIENT_MESSAGE_EVENT, SELECTION_NOTIFY_EVENT,
};
use x11rb::protocol::Event;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::{COPY_DEPTH_FROM_PARENT, CURRENT_TIME};
use xim::{
    attrs, read, write, write_to_vec, Attribute, AttributeName, ErrorCode, ErrorFlag,
    ForwardEventFlag, InputStyle, InputStyleList, Point, Request, XimWrite,
};

use crate::log::{log_info, log_warn};
use crate::session::{utf8_to_compound_text, IcKey};

/// Number of pre-interned property atoms cycled for XIM payloads > 20 bytes.
const DATA_ATOM_POOL_SIZE: usize = 16;

/// Maximum XIM payload size sent inline inside a format-8 `ClientMessageEvent`.
const CLIENT_MESSAGE_MAX_BYTES: usize = 20;

#[derive(Debug)]
pub enum TransportError {
    Connection(ConnectionError),
    Reply(ReplyError),
    ReplyOrId(ReplyOrIdError),
    ReadProtocol(xim::ReadError),
    InvalidReply,
    ClientNotExists,
    IdPoolExhausted,
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connection(err) => write!(f, "X11 connection error: {err}"),
            Self::Reply(err) => write!(f, "X11 reply error: {err}"),
            Self::ReplyOrId(err) => write!(f, "X11 reply/id error: {err}"),
            Self::ReadProtocol(err) => write!(f, "XIM protocol decode error: {err}"),
            Self::InvalidReply => write!(f, "invalid X11/XIM reply"),
            Self::ClientNotExists => write!(f, "unknown XIM input method or input context"),
            Self::IdPoolExhausted => write!(f, "XIM ID pool exhausted (65535 active items)"),
        }
    }
}

impl From<ConnectionError> for TransportError {
    fn from(err: ConnectionError) -> Self {
        Self::Connection(err)
    }
}

impl From<ReplyError> for TransportError {
    fn from(err: ReplyError) -> Self {
        Self::Reply(err)
    }
}

impl From<ReplyOrIdError> for TransportError {
    fn from(err: ReplyOrIdError) -> Self {
        Self::ReplyOrId(err)
    }
}

impl From<xim::ReadError> for TransportError {
    fn from(err: xim::ReadError) -> Self {
        Self::ReadProtocol(err)
    }
}

/// Result of processing an X11 event through `XimTransport::filter_event`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventOutcome {
    /// Event was consumed by the XIM transport.
    Handled,
    /// Event is not XIM-related (caller should inspect, e.g. `MappingNotify`).
    Ignored,
    /// Another XIM server claimed ownership of `@server=<name>` (`SelectionClear`).
    SelectionLost,
}

/// Wrapping, collision-free `NonZeroU16` ID pool (never panics after 65,535 allocations).
#[derive(Debug)]
pub struct IdPool<T> {
    next: u16,
    items: HashMap<NonZeroU16, T>,
}

impl<T> Default for IdPool<T> {
    fn default() -> Self {
        Self {
            next: 1,
            items: HashMap::new(),
        }
    }
}

impl<T> IdPool<T> {
    pub fn insert(&mut self, value: T) -> Option<(NonZeroU16, &mut T)> {
        if self.items.len() >= usize::from(u16::MAX) {
            return None;
        }
        let mut candidate = if self.next == 0 { 1 } else { self.next };
        loop {
            let Some(nz) = NonZeroU16::new(candidate) else {
                candidate = 1;
                continue;
            };
            if !self.items.contains_key(&nz) {
                self.next = if candidate == u16::MAX {
                    1
                } else {
                    candidate + 1
                };
                let entry = self.items.entry(nz).or_insert(value);
                return Some((nz, entry));
            }
            candidate = if candidate == u16::MAX {
                1
            } else {
                candidate + 1
            };
        }
    }

    pub fn get(&self, id: u16) -> Option<&T> {
        self.items.get(&NonZeroU16::new(id)?)
    }

    pub fn get_mut(&mut self, id: u16) -> Option<&mut T> {
        self.items.get_mut(&NonZeroU16::new(id)?)
    }

    pub fn remove(&mut self, id: u16) -> Option<T> {
        self.items.remove(&NonZeroU16::new(id)?)
    }

    pub fn drain(&mut self) -> impl Iterator<Item = (NonZeroU16, T)> + '_ {
        self.items.drain()
    }
}

/// Protocol-level InputContext metadata tracked by `XimTransport`.
#[derive(Debug, Clone)]
pub struct IcInfo {
    pub key: IcKey,
    pub client_win: u32,
    pub app_win: Option<NonZeroU32>,
    pub app_focus_win: Option<NonZeroU32>,
    pub input_style: InputStyle,
    pub preedit_spot: Point,
    pub line_space: u32,
    pub locale: String,
}

impl IcInfo {
    /// Returns the window whose coordinate space `preedit_spot` is relative to
    /// (`FocusWindow` per XIM spec, falling back to `ClientWindow`).
    pub fn target_window(&self) -> Option<u32> {
        self.app_focus_win
            .or(self.app_win)
            .map(NonZeroU32::get)
    }
}

struct ImEntry {
    locale: String,
    ics: IdPool<IcInfo>,
}

struct ClientConnection {
    client_win: u32,
    ims: IdPool<ImEntry>,
}

/// Callbacks implemented by `XimHandler` to handle decoded XIM 1.0 protocol events.
pub trait XimCallback<C: Connection> {
    fn input_styles(&self) -> &'static [InputStyle];
    fn filter_events(&self) -> u32;

    fn on_connect(&mut self);
    fn on_create_ic(
        &mut self,
        transport: &mut XimTransport<C>,
        ic: &IcInfo,
    ) -> Result<(), TransportError>;
    fn on_destroy_ic(&mut self, key: IcKey);
    fn on_reset_ic(
        &mut self,
        transport: &mut XimTransport<C>,
        ic: &IcInfo,
    ) -> Result<String, TransportError>;
    fn on_set_focus(&mut self, ic: &IcInfo);
    fn on_unset_focus(
        &mut self,
        transport: &mut XimTransport<C>,
        ic: &IcInfo,
    ) -> Result<(), TransportError>;
    fn on_set_ic_values(
        &mut self,
        transport: &mut XimTransport<C>,
        ic: &IcInfo,
    ) -> Result<(), TransportError>;
    fn on_forward_event(
        &mut self,
        transport: &mut XimTransport<C>,
        ic: &IcInfo,
        xev: &KeyPressEvent,
    ) -> Result<(), TransportError>;
    fn on_sync_reply(
        &mut self,
        transport: &mut XimTransport<C>,
        key: IcKey,
    ) -> Result<(), TransportError>;
    fn on_preedit_start_reply(&mut self, key: IcKey, return_value: i32);
    fn on_xim_error(
        &mut self,
        transport: &mut XimTransport<C>,
        key: Option<IcKey>,
        code: ErrorCode,
        detail: &str,
    ) -> Result<(), TransportError>;
}

struct XimAtoms {
    xim_servers: Atom,
    server_name: Atom,
    locales: Atom,
    transport: Atom,
    xim_xconnect: Atom,
    xim_protocol: Atom,
    data_ring: [Atom; DATA_ATOM_POOL_SIZE],
}

impl XimAtoms {
    fn intern(conn: &impl Connection, server_atom_name: &str) -> Result<Self, TransportError> {
        let intern_one = |name: &str| -> Result<Atom, TransportError> {
            Ok(conn.intern_atom(false, name.as_bytes())?.reply()?.atom)
        };

        let mut data_ring = [0u32; DATA_ATOM_POOL_SIZE];
        for (idx, slot) in data_ring.iter_mut().enumerate() {
            *slot = intern_one(&format!("_XIM_DATA_{idx}"))?;
        }

        Ok(Self {
            xim_servers: intern_one("XIM_SERVERS")?,
            server_name: intern_one(server_atom_name)?,
            locales: intern_one("LOCALES")?,
            transport: intern_one("TRANSPORT")?,
            xim_xconnect: intern_one("_XIM_XCONNECT")?,
            xim_protocol: intern_one("_XIM_PROTOCOL")?,
            data_ring,
        })
    }
}

/// Complete X11 XIM 1.0 server transport.
pub struct XimTransport<C: Connection> {
    conn: C,
    root_win: Window,
    im_win: Window,
    atoms: XimAtoms,
    locale_data: String,
    connections: HashMap<Window, ClientConnection>,
    next_data_atom: usize,
    buf: Vec<u8>,
}

impl<C: Connection> XimTransport<C> {
    pub fn init(
        conn: C,
        screen_num: usize,
        im_name: &str,
        locales: &str,
    ) -> Result<Self, TransportError> {
        let screen = conn
            .setup()
            .roots
            .get(screen_num)
            .ok_or(TransportError::InvalidReply)?;
        let root_win = screen.root;
        let root_visual = screen.root_visual;

        let im_win = conn.generate_id()?;
        conn.create_window(
            COPY_DEPTH_FROM_PARENT,
            im_win,
            root_win,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            root_visual,
            &Default::default(),
        )?;

        let server_atom_name = format!("@server={im_name}");
        let atoms = XimAtoms::intern(&conn, &server_atom_name)?;

        let reply = conn
            .get_property(
                false,
                root_win,
                atoms.xim_servers,
                AtomEnum::ATOM,
                0,
                u32::MAX,
            )?
            .reply()?;

        if reply.type_ != x11rb::NONE && reply.type_ != u32::from(AtomEnum::ATOM) {
            return Err(TransportError::InvalidReply);
        }

        let mut already_listed = false;
        if reply.type_ != x11rb::NONE {
            for prop in reply.value32().ok_or(TransportError::InvalidReply)? {
                if prop == atoms.server_name {
                    already_listed = true;
                    break;
                }
            }
        }

        conn.set_selection_owner(im_win, atoms.server_name, CURRENT_TIME)?;

        if !already_listed {
            conn.change_property32(
                PropMode::PREPEND,
                root_win,
                atoms.xim_servers,
                AtomEnum::ATOM,
                &[atoms.server_name],
            )?;
        }

        conn.flush()?;

        Ok(Self {
            conn,
            root_win,
            im_win,
            atoms,
            locale_data: format!("@locale={locales}"),
            connections: HashMap::new(),
            next_data_atom: 0,
            buf: Vec::with_capacity(1024),
        })
    }

    pub fn conn(&self) -> &C {
        &self.conn
    }

    /// Translates window-relative `(x, y)` (such as `XNSpotLocation`) to global
    /// root-window screen coordinates via `TranslateCoordinates`.
    pub fn translate_to_root(&self, win: u32, x: i16, y: i16) -> Option<(i16, i16)> {
        let reply = self
            .conn
            .translate_coordinates(win, self.root_win, x, y)
            .ok()?
            .reply()
            .ok()?;
        Some((reply.dst_x, reply.dst_y))
    }

    /// Encodes and transmits an XIM `Request` to `client_win` using format-8
    /// `ClientMessage` for payloads `<= 20` bytes and a pre-interned 16-atom
    /// property ring (`PropMode::REPLACE`) for larger payloads.
    pub fn send_req(&mut self, client_win: u32, req: &Request) -> Result<(), TransportError> {
        self.buf.clear();
        self.buf.resize(req.size(), 0);
        write(req, &mut self.buf);

        if self.buf.len() <= CLIENT_MESSAGE_MAX_BYTES {
            let mut data = [0u8; CLIENT_MESSAGE_MAX_BYTES];
            data[..self.buf.len()].copy_from_slice(&self.buf);
            self.conn.send_event(
                false,
                client_win,
                EventMask::NO_EVENT,
                ClientMessageEvent {
                    response_type: CLIENT_MESSAGE_EVENT,
                    format: 8,
                    sequence: 0,
                    window: client_win,
                    type_: self.atoms.xim_protocol,
                    data: data.into(),
                },
            )?;
        } else {
            let prop = self.atoms.data_ring[self.next_data_atom];
            self.next_data_atom = (self.next_data_atom + 1) % DATA_ATOM_POOL_SIZE;
            self.conn.change_property(
                PropMode::REPLACE,
                client_win,
                prop,
                AtomEnum::STRING,
                8,
                self.buf.len() as u32,
                &self.buf,
            )?;
            self.conn.send_event(
                false,
                client_win,
                EventMask::NO_EVENT,
                ClientMessageEvent {
                    response_type: CLIENT_MESSAGE_EVENT,
                    format: 32,
                    sequence: 0,
                    window: client_win,
                    type_: self.atoms.xim_protocol,
                    data: [self.buf.len() as u32, prop, 0, 0, 0].into(),
                },
            )?;
        }

        self.buf.clear();
        self.conn.flush()?;
        Ok(())
    }

    pub fn set_event_mask(
        &mut self,
        ic: &IcInfo,
        forward_event_mask: u32,
        synchronous_event_mask: u32,
    ) -> Result<(), TransportError> {
        self.send_req(
            ic.client_win,
            &Request::SetEventMask {
                input_method_id: ic.key.input_method_id,
                input_context_id: ic.key.input_context_id,
                forward_event_mask,
                synchronous_event_mask,
            },
        )
    }

    /// Gracefully tears down all active XIM connections, removes `@server=<name>`
    /// from the root window's `XIM_SERVERS` property (when still selection owner),
    /// and destroys `im_win`.
    pub fn shutdown(&mut self, handler: &mut impl XimCallback<C>) {
        let com_wins: Vec<Window> = self.connections.keys().copied().collect();
        for com_win in com_wins {
            self.teardown_connection(com_win, handler);
        }

        // Only remove our entry from XIM_SERVERS if another server has not taken over.
        let still_owner = self
            .conn
            .get_selection_owner(self.atoms.server_name)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|r| r.owner == self.im_win);

        if still_owner {
            if let Ok(cookie) = self.conn.get_property(
                false,
                self.root_win,
                self.atoms.xim_servers,
                AtomEnum::ATOM,
                0,
                u32::MAX,
            ) {
                if let Ok(reply) = cookie.reply() {
                    if reply.type_ == u32::from(AtomEnum::ATOM) {
                        if let Some(iter) = reply.value32() {
                            let remaining: Vec<u32> = iter
                                .filter(|&atom| atom != self.atoms.server_name)
                                .collect();
                            let _ = self.conn.change_property32(
                                PropMode::REPLACE,
                                self.root_win,
                                self.atoms.xim_servers,
                                AtomEnum::ATOM,
                                &remaining,
                            );
                        }
                    }
                }
            }
            let _ = self
                .conn
                .set_selection_owner(x11rb::NONE, self.atoms.server_name, CURRENT_TIME);
        }

        let _ = self.conn.destroy_window(self.im_win);
        let _ = self.conn.flush();
    }

    /// Dispatches an incoming X11 event through the XIM 1.0 protocol layer.
    pub fn filter_event(
        &mut self,
        event: &Event,
        handler: &mut impl XimCallback<C>,
    ) -> Result<EventOutcome, TransportError> {
        match event {
            Event::SelectionRequest(req) if req.owner == self.im_win => {
                if req.property == self.atoms.locales {
                    self.send_selection_notify(req, &self.locale_data)?;
                } else if req.property == self.atoms.transport {
                    self.send_selection_notify(req, "@transport=X/")?;
                }
                Ok(EventOutcome::Handled)
            }
            Event::SelectionClear(ev)
                if ev.owner == self.im_win && ev.selection == self.atoms.server_name =>
            {
                log_info!("lost XIM selection ownership (SelectionClear); exiting cleanly");
                Ok(EventOutcome::SelectionLost)
            }
            Event::DestroyNotify(ev) => {
                let dead_com_wins: Vec<Window> = self
                    .connections
                    .iter()
                    .filter_map(|(&com_win, conn)| (conn.client_win == ev.window).then_some(com_win))
                    .collect();
                if dead_com_wins.is_empty() {
                    return Ok(EventOutcome::Ignored);
                }
                for com_win in dead_com_wins {
                    log_info!(
                        "client window {} destroyed unexpectedly; cleaning up XIM connection",
                        ev.window
                    );
                    self.teardown_connection(com_win, handler);
                }
                Ok(EventOutcome::Handled)
            }
            Event::ClientMessage(msg) if msg.type_ == self.atoms.xim_xconnect => {
                self.handle_xconnect(msg)?;
                Ok(EventOutcome::Handled)
            }
            Event::ClientMessage(msg) if msg.type_ == self.atoms.xim_protocol => {
                self.handle_protocol_message(msg, handler)?;
                Ok(EventOutcome::Handled)
            }
            _ => Ok(EventOutcome::Ignored),
        }
    }

    fn handle_xconnect(&mut self, msg: &ClientMessageEvent) -> Result<(), TransportError> {
        let client_win = msg.data.as_data32()[0];
        let com_win = self.conn.generate_id()?;
        self.conn.create_window(
            COPY_DEPTH_FROM_PARENT,
            com_win,
            self.im_win,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &Default::default(),
        )?;

        // Monitor client_win destruction so crashed/killed X11 apps never leak
        // XIM connections or daemon ContextIds (mirrors xcb-imdkit).
        let _ = self.conn.change_window_attributes(
            client_win,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
        );

        self.conn.send_event(
            false,
            client_win,
            EventMask::NO_EVENT,
            ClientMessageEvent {
                format: 32,
                type_: self.atoms.xim_xconnect,
                data: [com_win, 0, 0, 0, 0].into(),
                response_type: CLIENT_MESSAGE_EVENT,
                sequence: 0,
                window: client_win,
            },
        )?;
        self.conn.flush()?;

        self.connections.insert(
            com_win,
            ClientConnection {
                client_win,
                ims: IdPool::default(),
            },
        );
        Ok(())
    }

    fn handle_protocol_message(
        &mut self,
        msg: &ClientMessageEvent,
        handler: &mut impl XimCallback<C>,
    ) -> Result<(), TransportError> {
        let com_win = msg.window;
        if !self.connections.contains_key(&com_win) {
            log_warn!("ignoring _XIM_PROTOCOL for unknown com_win={com_win}");
            return Ok(());
        }

        let req = if msg.format == 32 {
            let [length, atom, ..] = msg.data.as_data32();
            let data = self
                .conn
                .get_property(true, com_win, atom, AtomEnum::ANY, 0, length)?
                .reply()?
                .value;
            read::<Request>(&data)?
        } else {
            read::<Request>(&msg.data.as_data8())?
        };

        self.dispatch_request(com_win, req, handler)
    }

    fn dispatch_request(
        &mut self,
        com_win: Window,
        req: Request,
        handler: &mut impl XimCallback<C>,
    ) -> Result<(), TransportError> {
        let client_win = self
            .connections
            .get(&com_win)
            .ok_or(TransportError::ClientNotExists)?
            .client_win;

        match req {
            Request::Connect { .. } => {
                self.send_req(
                    client_win,
                    &Request::ConnectReply {
                        server_major_protocol_version: 1,
                        server_minor_protocol_version: 0,
                    },
                )?;
                handler.on_connect();
            }

            Request::Disconnect {} => {
                self.teardown_connection(com_win, handler);
                let _ = self.send_req(client_win, &Request::DisconnectReply {});
            }

            Request::Open { locale } => {
                let conn = self
                    .connections
                    .get_mut(&com_win)
                    .ok_or(TransportError::ClientNotExists)?;
                let (im_id, _) = conn
                    .ims
                    .insert(ImEntry {
                        locale,
                        ics: IdPool::default(),
                    })
                    .ok_or(TransportError::IdPoolExhausted)?;
                self.send_req(
                    client_win,
                    &Request::OpenReply {
                        input_method_id: im_id.get(),
                        im_attrs: vec![attrs::QUERY_INPUT_STYLE],
                        ic_attrs: vec![
                            attrs::INPUT_STYLE,
                            attrs::CLIENTWIN,
                            attrs::FOCUSWIN,
                            attrs::FILTER_EVENTS,
                            attrs::PREEDIT_ATTRIBUTES,
                            attrs::STATUS_ATTRIBUTES,
                            attrs::FONT_SET,
                            attrs::AREA,
                            attrs::AREA_NEEDED,
                            attrs::COLOR_MAP,
                            attrs::STD_COLOR_MAP,
                            attrs::FOREGROUND,
                            attrs::BACKGROUND,
                            attrs::BACKGROUND_PIXMAP,
                            attrs::SPOT_LOCATION,
                            attrs::LINE_SPACE,
                            attrs::SEPARATOR_OF_NESTED_LIST,
                        ],
                    },
                )?;
            }

            Request::Close { input_method_id } => {
                let removed_keys: Vec<IcKey> = self
                    .connections
                    .get_mut(&com_win)
                    .and_then(|conn| conn.ims.remove(input_method_id))
                    .map(|mut im| im.ics.drain().map(|(_, ic)| ic.key).collect())
                    .unwrap_or_default();
                for key in removed_keys {
                    handler.on_destroy_ic(key);
                }
                self.send_req(client_win, &Request::CloseReply { input_method_id })?;
            }

            Request::QueryExtension {
                input_method_id, ..
            } => {
                self.send_req(
                    client_win,
                    &Request::QueryExtensionReply {
                        input_method_id,
                        extensions: Vec::new(),
                    },
                )?;
            }

            Request::EncodingNegotiation {
                input_method_id,
                encodings,
                ..
            } => {
                let index = encodings
                    .iter()
                    .position(|e| e.starts_with("COMPOUND_TEXT"))
                    .map_or(-1i16, |pos| pos as i16);
                self.send_req(
                    client_win,
                    &Request::EncodingNegotiationReply {
                        input_method_id,
                        category: 0,
                        index,
                    },
                )?;
            }

            Request::GetImValues {
                input_method_id,
                im_attributes,
            } => {
                let mut out = Vec::with_capacity(im_attributes.len());
                for name in im_attributes.into_iter().filter_map(attrs::get_name) {
                    match name {
                        AttributeName::QueryInputStyle => {
                            out.push(Attribute {
                                id: attrs::get_id(name),
                                value: write_to_vec(InputStyleList {
                                    styles: handler.input_styles().to_vec(),
                                }),
                            });
                        }
                        _ => {
                            self.send_error(
                                client_win,
                                ErrorCode::BadName,
                                "Unknown IM attribute name",
                                NonZeroU16::new(input_method_id),
                                None,
                            )?;
                            return Ok(());
                        }
                    }
                }
                self.send_req(
                    client_win,
                    &Request::GetImValuesReply {
                        input_method_id,
                        im_attributes: out,
                    },
                )?;
            }

            Request::CreateIc {
                input_method_id,
                ic_attributes,
            } => {
                let ic_snapshot = {
                    let conn = self
                        .connections
                        .get_mut(&com_win)
                        .ok_or(TransportError::ClientNotExists)?;
                    let im = conn
                        .ims
                        .get_mut(input_method_id)
                        .ok_or(TransportError::ClientNotExists)?;
                    let mut ic = IcInfo {
                        key: IcKey {
                            com_win,
                            input_method_id,
                            input_context_id: 1,
                        },
                        client_win,
                        app_win: None,
                        app_focus_win: None,
                        input_style: InputStyle::empty(),
                        preedit_spot: Point { x: 0, y: 0 },
                        line_space: 0,
                        locale: im.locale.clone(),
                    };
                    apply_ic_attributes(&mut ic, ic_attributes);
                    let (ic_id, slot) = im.ics.insert(ic).ok_or(TransportError::IdPoolExhausted)?;
                    slot.key.input_context_id = ic_id.get();
                    slot.clone()
                };

                self.send_req(
                    client_win,
                    &Request::CreateIcReply {
                        input_method_id,
                        input_context_id: ic_snapshot.key.input_context_id,
                    },
                )?;
                handler.on_create_ic(self, &ic_snapshot)?;
            }

            Request::DestroyIc {
                input_method_id,
                input_context_id,
            } => {
                if let Some(ic) = self
                    .connections
                    .get_mut(&com_win)
                    .and_then(|conn| conn.ims.get_mut(input_method_id))
                    .and_then(|im| im.ics.remove(input_context_id))
                {
                    handler.on_destroy_ic(ic.key);
                }
                self.send_req(
                    client_win,
                    &Request::DestroyIcReply {
                        input_method_id,
                        input_context_id,
                    },
                )?;
            }

            Request::GetIcValues {
                input_method_id,
                input_context_id,
                ic_attributes,
            } => {
                let ic = self
                    .get_ic(com_win, input_method_id, input_context_id)?
                    .clone();
                let mut out = Vec::with_capacity(ic_attributes.len());
                for name in ic_attributes.into_iter().filter_map(attrs::get_name) {
                    match name {
                        AttributeName::InputStyle => out.push(Attribute {
                            id: attrs::get_id(name),
                            value: write_to_vec(ic.input_style),
                        }),
                        AttributeName::ClientWindow => out.push(Attribute {
                            id: attrs::get_id(name),
                            value: write_to_vec(ic.app_win.map_or(0, NonZeroU32::get)),
                        }),
                        AttributeName::FocusWindow => out.push(Attribute {
                            id: attrs::get_id(name),
                            value: write_to_vec(ic.app_focus_win.map_or(0, NonZeroU32::get)),
                        }),
                        AttributeName::FilterEvents => out.push(Attribute {
                            id: attrs::get_id(name),
                            value: write_to_vec(handler.filter_events()),
                        }),
                        AttributeName::QueryInputStyle => {
                            self.send_error(
                                client_win,
                                ErrorCode::BadName,
                                "QueryInputStyle is an IM attribute, not an IC attribute",
                                NonZeroU16::new(input_method_id),
                                NonZeroU16::new(input_context_id),
                            )?;
                            return Ok(());
                        }
                        _ => {}
                    }
                }
                self.send_req(
                    client_win,
                    &Request::GetIcValuesReply {
                        input_method_id,
                        input_context_id,
                        ic_attributes: out,
                    },
                )?;
            }

            Request::SetIcValues {
                input_method_id,
                input_context_id,
                ic_attributes,
            } => {
                let ic_snapshot = {
                    let ic = self.get_ic_mut(com_win, input_method_id, input_context_id)?;
                    apply_ic_attributes(ic, ic_attributes);
                    ic.clone()
                };
                self.send_req(
                    client_win,
                    &Request::SetIcValuesReply {
                        input_method_id,
                        input_context_id,
                    },
                )?;
                handler.on_set_ic_values(self, &ic_snapshot)?;
            }

            Request::ResetIc {
                input_method_id,
                input_context_id,
            } => {
                let ic = self
                    .get_ic(com_win, input_method_id, input_context_id)?
                    .clone();
                let committed = handler.on_reset_ic(self, &ic)?;
                // Spec-compliant empty reply: 0 bytes when nothing was flushed
                // (avoids xim 0.6.0's spurious 6-byte `\x1B%G\x1B%@` empty escape).
                let preedit_string = encode_reset_reply(&committed);
                self.send_req(
                    client_win,
                    &Request::ResetIcReply {
                        input_method_id,
                        input_context_id,
                        preedit_string,
                    },
                )?;
            }

            Request::SetIcFocus {
                input_method_id,
                input_context_id,
            } => {
                let ic = self
                    .get_ic(com_win, input_method_id, input_context_id)?
                    .clone();
                handler.on_set_focus(&ic);
            }

            Request::UnsetIcFocus {
                input_method_id,
                input_context_id,
            } => {
                let ic = self
                    .get_ic(com_win, input_method_id, input_context_id)?
                    .clone();
                handler.on_unset_focus(self, &ic)?;
            }

            Request::ForwardEvent {
                input_method_id,
                input_context_id,
                serial_number: _,
                flag,
                xev,
            } => {
                let ic = self
                    .get_ic(com_win, input_method_id, input_context_id)?
                    .clone();
                let x11_ev = deserialize_xevent(&xev);
                handler.on_forward_event(self, &ic, &x11_ev)?;

                if flag.contains(ForwardEventFlag::SYNCHRONOUS) {
                    self.send_req(
                        client_win,
                        &Request::SyncReply {
                            input_method_id,
                            input_context_id,
                        },
                    )?;
                }
            }

            Request::Sync {
                input_method_id,
                input_context_id,
            } => {
                self.send_req(
                    client_win,
                    &Request::SyncReply {
                        input_method_id,
                        input_context_id,
                    },
                )?;
            }

            Request::SyncReply {
                input_method_id,
                input_context_id,
            } => {
                handler.on_sync_reply(
                    self,
                    IcKey {
                        com_win,
                        input_method_id,
                        input_context_id,
                    },
                )?;
            }

            Request::PreeditStartReply {
                input_method_id,
                input_context_id,
                return_value,
            } => {
                handler.on_preedit_start_reply(
                    IcKey {
                        com_win,
                        input_method_id,
                        input_context_id,
                    },
                    return_value,
                );
            }

            Request::Error {
                input_method_id,
                input_context_id,
                code,
                detail,
                flag,
            } => {
                let key = if flag.contains(ErrorFlag::INPUT_METHOD_ID_VALID)
                    && flag.contains(ErrorFlag::INPUT_CONTEXT_ID_VALID)
                {
                    Some(IcKey {
                        com_win,
                        input_method_id,
                        input_context_id,
                    })
                } else {
                    None
                };
                handler.on_xim_error(self, key, code, &detail)?;
            }

            other => {
                log_warn!("ignoring unhandled XIM request: {}", other.name());
            }
        }

        Ok(())
    }

    fn teardown_connection(&mut self, com_win: Window, handler: &mut impl XimCallback<C>) {
        if let Some(mut conn) = self.connections.remove(&com_win) {
            for (_, mut im) in conn.ims.drain() {
                for (_, ic) in im.ics.drain() {
                    handler.on_destroy_ic(ic.key);
                }
            }
            let _ = self.conn.destroy_window(com_win);
        }
    }

    fn get_ic(
        &self,
        com_win: Window,
        im_id: u16,
        ic_id: u16,
    ) -> Result<&IcInfo, TransportError> {
        self.connections
            .get(&com_win)
            .and_then(|c| c.ims.get(im_id))
            .and_then(|im| im.ics.get(ic_id))
            .ok_or(TransportError::ClientNotExists)
    }

    fn get_ic_mut(
        &mut self,
        com_win: Window,
        im_id: u16,
        ic_id: u16,
    ) -> Result<&mut IcInfo, TransportError> {
        self.connections
            .get_mut(&com_win)
            .and_then(|c| c.ims.get_mut(im_id))
            .and_then(|im| im.ics.get_mut(ic_id))
            .ok_or(TransportError::ClientNotExists)
    }

    fn send_error(
        &mut self,
        client_win: u32,
        code: ErrorCode,
        detail: &str,
        im_id: Option<NonZeroU16>,
        ic_id: Option<NonZeroU16>,
    ) -> Result<(), TransportError> {
        let mut flag = ErrorFlag::empty();
        let input_method_id = match im_id {
            Some(id) => {
                flag |= ErrorFlag::INPUT_METHOD_ID_VALID;
                id.get()
            }
            None => 0,
        };
        let input_context_id = match ic_id {
            Some(id) => {
                flag |= ErrorFlag::INPUT_CONTEXT_ID_VALID;
                id.get()
            }
            None => 0,
        };
        self.send_req(
            client_win,
            &Request::Error {
                input_method_id,
                input_context_id,
                code,
                detail: detail.to_string(),
                flag,
            },
        )
    }

    fn send_selection_notify(
        &self,
        req: &SelectionRequestEvent,
        data: &str,
    ) -> Result<(), TransportError> {
        let notify = SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT,
            property: req.property,
            time: req.time,
            target: req.target,
            selection: req.selection,
            requestor: req.requestor,
            sequence: 0,
        };
        self.conn.change_property8(
            PropMode::REPLACE,
            req.requestor,
            req.property,
            req.target,
            data.as_bytes(),
        )?;
        self.conn
            .send_event(false, req.requestor, EventMask::NO_EVENT, notify)?;
        self.conn.flush()?;
        Ok(())
    }
}

/// Encodes `ResetIcReply` payload: empty `Vec` when empty, Compound Text when non-empty.
pub fn encode_reset_reply(committed: &str) -> Vec<u8> {
    if committed.is_empty() {
        Vec::new()
    } else {
        utf8_to_compound_text(committed)
    }
}

fn apply_ic_attributes(ic: &mut IcInfo, attributes: Vec<Attribute>) {
    for attr in attributes {
        let Some(name) = attrs::get_name(attr.id) else {
            continue;
        };
        match name {
            AttributeName::InputStyle => {
                if let Ok(style) = read(&attr.value) {
                    ic.input_style = style;
                }
            }
            AttributeName::ClientWindow => {
                ic.app_win = read(&attr.value).ok().and_then(NonZeroU32::new);
            }
            AttributeName::FocusWindow => {
                ic.app_focus_win = read(&attr.value).ok().and_then(NonZeroU32::new);
            }
            AttributeName::PreeditAttributes => {
                let mut slice = &attr.value[..];
                while !slice.is_empty() {
                    let Ok(nested) = read::<Attribute>(slice) else {
                        break;
                    };
                    let step = nested.size();
                    if step == 0 || step > slice.len() {
                        break;
                    }
                    slice = &slice[step..];
                    match attrs::get_name(nested.id) {
                        Some(AttributeName::SpotLocation) => {
                            if let Ok(spot) = read(&nested.value) {
                                ic.preedit_spot = spot;
                            }
                        }
                        Some(AttributeName::LineSpace) => {
                            if let Ok(line_space) = read::<u32>(&nested.value) {
                                ic.line_space = line_space;
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
}

fn deserialize_xevent(ev: &xim::XEvent) -> KeyPressEvent {
    KeyPressEvent {
        response_type: ev.response_type,
        detail: ev.detail,
        sequence: ev.sequence,
        time: ev.time,
        root: ev.root,
        event: ev.event,
        child: ev.child,
        root_x: ev.root_x,
        root_y: ev.root_y,
        event_x: ev.event_x,
        event_y: ev.event_y,
        state: ev.state.into(),
        same_screen: ev.same_screen,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn id_pool_wraps_past_65535_without_panicking_and_skips_occupied_slots() {
        let mut pool = IdPool::default();
        // Hold ID 1 alive across full u16 wraparound.
        let (first, _) = pool.insert("persistent").expect("id 1");
        assert_eq!(first.get(), 1);

        // Allocate and immediately free 70,000 IDs (exceeds u16::MAX = 65,535).
        for step in 0..70_000u32 {
            let (id, _) = pool.insert("ephemeral").expect("must wrap safely");
            assert_ne!(id.get(), 1, "must skip occupied slot 1 at step {step}");
            assert!(pool.remove(id.get()).is_some());
        }

        assert_eq!(pool.get(1), Some(&"persistent"));
    }

    #[test]
    fn encode_reset_reply_is_zero_bytes_when_empty_and_compound_text_when_non_empty() {
        assert!(encode_reset_reply("").is_empty());
        assert_eq!(encode_reset_reply("가"), utf8_to_compound_text("가"));
    }

    #[test]
    fn apply_ic_attributes_extracts_spot_line_space_and_focus_window_priority() {
        let mut ic = IcInfo {
            key: IcKey {
                com_win: 1,
                input_method_id: 1,
                input_context_id: 1,
            },
            client_win: 10,
            app_win: None,
            app_focus_win: None,
            input_style: InputStyle::empty(),
            preedit_spot: Point { x: 0, y: 0 },
            line_space: 0,
            locale: "ko_KR.UTF-8".into(),
        };

        let mut nested = write_to_vec(Attribute {
            id: attrs::get_id(AttributeName::SpotLocation),
            value: write_to_vec(Point { x: 120, y: 45 }),
        });
        nested.extend_from_slice(&write_to_vec(Attribute {
            id: attrs::get_id(AttributeName::LineSpace),
            value: write_to_vec(24u32),
        }));

        apply_ic_attributes(
            &mut ic,
            vec![
                Attribute {
                    id: attrs::get_id(AttributeName::ClientWindow),
                    value: write_to_vec(100u32),
                },
                Attribute {
                    id: attrs::get_id(AttributeName::PreeditAttributes),
                    value: nested,
                },
            ],
        );
        assert_eq!(ic.preedit_spot, Point { x: 120, y: 45 });
        assert_eq!(ic.line_space, 24);
        assert_eq!(ic.target_window(), Some(100));

        // FocusWindow overrides ClientWindow as SpotLocation coordinate origin.
        apply_ic_attributes(
            &mut ic,
            vec![Attribute {
                id: attrs::get_id(AttributeName::FocusWindow),
                value: write_to_vec(200u32),
            }],
        );
        assert_eq!(ic.target_window(), Some(200));
    }
}
