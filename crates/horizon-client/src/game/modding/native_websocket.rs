//! `websocket_open`, `websocket_send` and `websocket_close`: a client mod's long-lived WebSocket on a thread of
//! its own, its events answered through `websocket_event` at the start of a later client tick.
use super::Game;
use super::native_http::{ActiveLimit, Slot};
use horizon_server_files::mod_http::{Allowed, Target, allow_public_websocket};
use mod_api::{
    MAX_WEBSOCKET_MESSAGE, WebSocketError, WebSocketEvent, WebSocketMessage, WebSocketRefusal,
    WebSocketTicket,
};
use std::collections::{HashMap, VecDeque};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::mpsc::{
    Receiver, Sender, SyncSender, TryRecvError, TrySendError, channel, sync_channel,
};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Error as WsError, Message, client_tls_with_config};

/// How many WebSockets may be open or connecting at once, all mods together.
const MAX_ACTIVE_WEBSOCKET: usize = 32;
/// How many one mod may hold.
const MAX_OPEN_WEBSOCKETS: usize = 4;
/// How many events one tick hands to mods.
const EVENTS_PER_TICK: usize = 32;
/// How many outgoing messages may wait for one connection.
const OUTGOING_QUEUE: usize = 64;
/// How long a handshake may take.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// How often the connection thread wakes to send queued messages and check for shutdown.
const READ_POLL: Duration = Duration::from_millis(50);

static ACTIVE: LazyLock<Arc<ActiveLimit>> = LazyLock::new(|| {
    Arc::new(ActiveLimit::with_per_mod(
        MAX_ACTIVE_WEBSOCKET,
        MAX_OPEN_WEBSOCKETS,
    ))
});

enum Command {
    Send(WebSocketMessage),
    Close,
}

pub(super) struct WsEvent {
    pub(super) owner: &'static str,
    pub(super) ticket: WebSocketTicket,
    pub(super) token: u64,
    pub(super) event: WebSocketEvent,
}

struct Socket {
    owner: &'static str,
    commands: SyncSender<Command>,
    closed: bool,
    _slot: Arc<Slot>,
}

/// The connections of the running client world: dropped whenever a world opens or closes, so events never reach
/// the next world; the connection threads wake on the closed channels and exit.
pub(super) struct WebSocketQueue {
    next_id: u64,
    sockets: HashMap<u64, Socket>,
    send: Sender<WsEvent>,
    receive: Receiver<WsEvent>,
    ready: VecDeque<WsEvent>,
    given: usize,
    active: Arc<ActiveLimit>,
}

impl Default for WebSocketQueue {
    fn default() -> Self {
        Self::with(ACTIVE.clone())
    }
}

impl WebSocketQueue {
    fn with(active: Arc<ActiveLimit>) -> Self {
        let (send, receive) = channel();
        Self {
            next_id: 0,
            sockets: HashMap::new(),
            send,
            receive,
            ready: VecDeque::new(),
            given: 0,
            active,
        }
    }

    pub(super) fn clear(&mut self) {
        *self = Self::with(self.active.clone());
    }

    pub(super) fn open(
        &mut self,
        owner: &'static str,
        url: &str,
        token: u64,
    ) -> Result<WebSocketTicket, WebSocketRefusal> {
        let allowed = allow_public_websocket(url).map_err(|_| WebSocketRefusal::InvalidUrl)?;
        self.open_allowed(owner, allowed, token)
    }

    fn open_allowed(
        &mut self,
        owner: &'static str,
        allowed: Allowed,
        token: u64,
    ) -> Result<WebSocketTicket, WebSocketRefusal> {
        let slot = self.active.take(owner).ok_or(WebSocketRefusal::TooMany)?;
        let ticket = WebSocketTicket(self.next_id + 1);
        let (commands, command_rx) = sync_channel(OUTGOING_QUEUE);
        let send = self.send.clone();
        std::thread::Builder::new()
            .name("mod-websocket".into())
            .spawn(move || run(allowed, owner, ticket, token, send, command_rx))
            .map_err(|_| WebSocketRefusal::TooMany)?;
        self.sockets.insert(
            ticket.0,
            Socket {
                owner,
                commands,
                closed: false,
                _slot: slot,
            },
        );
        self.next_id += 1;
        Ok(ticket)
    }

    fn socket(
        &mut self,
        owner: &'static str,
        ticket: WebSocketTicket,
    ) -> Result<&mut Socket, WebSocketError> {
        let socket = self
            .sockets
            .get_mut(&ticket.0)
            .ok_or(WebSocketError::NotFound)?;
        if socket.owner != owner {
            return Err(WebSocketError::NotFound);
        }
        if socket.closed {
            return Err(WebSocketError::Closed);
        }
        Ok(socket)
    }

    pub(super) fn send(
        &mut self,
        owner: &'static str,
        ticket: WebSocketTicket,
        message: &WebSocketMessage,
    ) -> Result<(), WebSocketError> {
        let size = match message {
            WebSocketMessage::Text(text) => text.len(),
            WebSocketMessage::Binary(data) => data.len(),
            _ => return Err(WebSocketError::TooLarge),
        };
        if size > MAX_WEBSOCKET_MESSAGE {
            return Err(WebSocketError::TooLarge);
        }
        let socket = self.socket(owner, ticket)?;
        match socket.commands.try_send(Command::Send(message.clone())) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => Err(WebSocketError::Busy),
            Err(TrySendError::Disconnected(_)) => Err(WebSocketError::Closed),
        }
    }

    pub(super) fn close(
        &mut self,
        owner: &'static str,
        ticket: WebSocketTicket,
    ) -> Result<(), WebSocketError> {
        let socket = self.socket(owner, ticket)?;
        match socket.commands.try_send(Command::Close) {
            Ok(()) => {
                socket.closed = true;
                Ok(())
            }
            Err(TrySendError::Full(_)) => Err(WebSocketError::Busy),
            Err(TrySendError::Disconnected(_)) => Err(WebSocketError::Closed),
        }
    }

    pub(super) fn take_arrived(&mut self) {
        self.ready.extend(self.receive.try_iter());
        self.given = 0;
    }

    pub(super) fn pop_ready(&mut self) -> Option<WsEvent> {
        if self.given >= EVENTS_PER_TICK {
            return None;
        }
        let event = self.ready.pop_front()?;
        self.given += 1;
        if matches!(
            event.event,
            WebSocketEvent::Closed { .. } | WebSocketEvent::Failed
        ) && let Some(socket) = self.sockets.get(&event.ticket.0)
            && socket.owner == event.owner
        {
            self.sockets.remove(&event.ticket.0);
        }
        Some(event)
    }
}

#[derive(Clone, Default)]
pub(super) struct SharedWebSocketQueue(Arc<Mutex<WebSocketQueue>>);

impl SharedWebSocketQueue {
    fn lock(&self) -> std::sync::MutexGuard<'_, WebSocketQueue> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn clear(&self) {
        self.lock().clear();
    }

    pub(super) fn open(
        &self,
        owner: &'static str,
        url: &str,
        token: u64,
    ) -> Result<WebSocketTicket, WebSocketRefusal> {
        self.lock().open(owner, url, token)
    }

    pub(super) fn send(
        &self,
        owner: &'static str,
        ticket: WebSocketTicket,
        message: &WebSocketMessage,
    ) -> Result<(), WebSocketError> {
        self.lock().send(owner, ticket, message)
    }

    pub(super) fn close(
        &self,
        owner: &'static str,
        ticket: WebSocketTicket,
    ) -> Result<(), WebSocketError> {
        self.lock().close(owner, ticket)
    }

    pub(super) fn take_arrived(&self) {
        self.lock().take_arrived();
    }

    pub(super) fn pop_ready(&self) -> Option<WsEvent> {
        self.lock().pop_ready()
    }
}

fn emit(
    send: &Sender<WsEvent>,
    owner: &'static str,
    ticket: WebSocketTicket,
    token: u64,
    event: WebSocketEvent,
) {
    let _ = send.send(WsEvent {
        owner,
        ticket,
        token,
        event,
    });
}

fn run(
    allowed: Allowed,
    owner: &'static str,
    ticket: WebSocketTicket,
    token: u64,
    events: Sender<WsEvent>,
    commands: Receiver<Command>,
) {
    let addresses = match &allowed.host {
        Target::Address(ip) => vec![SocketAddr::new(*ip, allowed.port)],
        Target::Name(name) => match resolve(name, allowed.port) {
            Ok(addresses) => addresses,
            Err(()) => {
                emit(&events, owner, ticket, token, WebSocketEvent::Failed);
                return;
            }
        },
    };
    if addresses.is_empty()
        || addresses
            .iter()
            .any(|address| !allowed.may_dial(address.ip()))
    {
        log::warn!(
            "mod {owner}: websocket_open: refused: the host resolves to a non-public address"
        );
        emit(&events, owner, ticket, token, WebSocketEvent::Failed);
        return;
    }
    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    let Some(stream) = connect_any(&addresses, deadline) else {
        emit(&events, owner, ticket, token, WebSocketEvent::Failed);
        return;
    };
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT));
    let _ = stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT));
    let mut ws = match client_tls_with_config(allowed.url.as_str(), stream, None, None) {
        Ok((ws, _)) => ws,
        Err(error) => {
            log::warn!("mod {owner}: websocket_open: handshake failed: {error:?}");
            emit(&events, owner, ticket, token, WebSocketEvent::Failed);
            return;
        }
    };
    match ws.get_mut() {
        MaybeTlsStream::Plain(stream) => {
            let _ = stream.set_read_timeout(Some(READ_POLL));
        }
        MaybeTlsStream::Rustls(stream) => {
            let _ = stream.sock.set_read_timeout(Some(READ_POLL));
        }
        _ => {}
    }
    emit(&events, owner, ticket, token, WebSocketEvent::Open);

    loop {
        loop {
            match commands.try_recv() {
                Ok(Command::Send(WebSocketMessage::Text(text))) => {
                    if ws.send(Message::text(text)).is_err() {
                        emit(&events, owner, ticket, token, WebSocketEvent::Failed);
                        return;
                    }
                }
                Ok(Command::Send(WebSocketMessage::Binary(data))) => {
                    if ws.send(Message::binary(data)).is_err() {
                        emit(&events, owner, ticket, token, WebSocketEvent::Failed);
                        return;
                    }
                }
                Ok(Command::Send(_)) => {}
                Ok(Command::Close) => {
                    let _ = ws.close(None);
                    let _ = ws.flush();
                    emit(
                        &events,
                        owner,
                        ticket,
                        token,
                        WebSocketEvent::Closed {
                            code: 1000,
                            reason: String::new(),
                        },
                    );
                    return;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    let _ = ws.close(None);
                    let _ = ws.flush();
                    return;
                }
            }
        }
        match ws.read() {
            Ok(Message::Text(text)) => {
                let text = text.to_string();
                if text.len() > MAX_WEBSOCKET_MESSAGE {
                    log::warn!("mod {owner}: websocket_open: dropped an over-large text message");
                } else {
                    emit(&events, owner, ticket, token, WebSocketEvent::Text { text });
                }
            }
            Ok(Message::Binary(data)) => {
                if data.len() > MAX_WEBSOCKET_MESSAGE {
                    log::warn!("mod {owner}: websocket_open: dropped an over-large binary message");
                } else {
                    emit(
                        &events,
                        owner,
                        ticket,
                        token,
                        WebSocketEvent::Binary {
                            data: data.to_vec(),
                        },
                    );
                }
            }
            Ok(Message::Close(frame)) => {
                let (code, reason) = frame
                    .map(|frame| (u16::from(frame.code), frame.reason.to_string()))
                    .unwrap_or((1005, String::new()));
                let _ = ws.close(None);
                let _ = ws.flush();
                emit(
                    &events,
                    owner,
                    ticket,
                    token,
                    WebSocketEvent::Closed { code, reason },
                );
                return;
            }
            Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_)) => {}
            Err(WsError::Io(error))
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(WsError::ConnectionClosed | WsError::AlreadyClosed) => {
                emit(
                    &events,
                    owner,
                    ticket,
                    token,
                    WebSocketEvent::Closed {
                        code: 1006,
                        reason: String::new(),
                    },
                );
                return;
            }
            Err(error) => {
                log::warn!("mod {owner}: websocket_open: connection ended: {error}");
                emit(
                    &events,
                    owner,
                    ticket,
                    token,
                    WebSocketEvent::Closed {
                        code: 1006,
                        reason: String::new(),
                    },
                );
                return;
            }
        }
    }
}

fn resolve(name: &str, port: u16) -> Result<Vec<SocketAddr>, ()> {
    (name, port)
        .to_socket_addrs()
        .map(Iterator::collect)
        .map_err(|_| ())
}

fn connect_any(addresses: &[SocketAddr], deadline: Instant) -> Option<TcpStream> {
    for address in addresses {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return None;
        }
        if let Ok(stream) = TcpStream::connect_timeout(address, left) {
            return Some(stream);
        }
    }
    None
}

impl Game<'_> {
    fn websocket_owner(&self) -> Result<&'static str, WebSocketError> {
        let owner =
            mod_api::content::crash::current_native_mod().ok_or(WebSocketError::NotInMod)?;
        if !self.options.execution_role.is_client()
            || self.native_grant(|native| native.websocket).is_none()
        {
            log::warn!(
                "mod {owner}: websocket: refused (no `[native] websocket` in its loaded package)"
            );
            return Err(WebSocketError::NotPermitted);
        }
        Ok(owner)
    }

    /// `websocket_open`: a public WebSocket, its events answered through `websocket_event` later.
    pub(in crate::game) fn websocket_open(
        &mut self,
        url: &str,
        token: u64,
    ) -> Result<WebSocketTicket, WebSocketRefusal> {
        let owner =
            mod_api::content::crash::current_native_mod().ok_or(WebSocketRefusal::NotInMod)?;
        if !self.options.execution_role.is_client()
            || self.native_grant(|native| native.websocket).is_none()
        {
            log::warn!(
                "mod {owner}: websocket_open: refused (no `[native] websocket` in its loaded package)"
            );
            return Err(WebSocketRefusal::NotPermitted);
        }
        let result = self.native_lifecycle.websocket.open(owner, url, token);
        if let Err(refusal) = &result {
            log::warn!("mod {owner}: websocket_open: refused ({refusal:?})");
        }
        result
    }

    /// `websocket_send`: queue a message on the calling mod's connection.
    pub(in crate::game) fn websocket_send(
        &mut self,
        socket: WebSocketTicket,
        message: &WebSocketMessage,
    ) -> Result<(), WebSocketError> {
        let owner = self.websocket_owner()?;
        self.native_lifecycle.websocket.send(owner, socket, message)
    }

    /// `websocket_close`: ask the calling mod's connection to close cleanly.
    pub(in crate::game) fn websocket_close(
        &mut self,
        socket: WebSocketTicket,
    ) -> Result<(), WebSocketError> {
        let owner = self.websocket_owner()?;
        self.native_lifecycle.websocket.close(owner, socket)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use tungstenite::accept;

    fn wait(queue: &mut WebSocketQueue, mut done: impl FnMut(&WsEvent) -> bool) -> WsEvent {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            queue.take_arrived();
            while let Some(event) = queue.pop_ready() {
                if done(&event) {
                    return event;
                }
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for a websocket event"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// A local echo server stands in for a public host: Open, a text echo, then a clean close, all with the
    /// caller's token and only its owner.
    #[test]
    fn websocket_round_trip_delivers_events_with_the_token() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut ws = accept(stream).unwrap();
            while let Ok(message) = ws.read() {
                match message {
                    Message::Text(text) => ws.send(Message::text(text)).unwrap(),
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        });
        let mut queue = WebSocketQueue::default();
        let allowed = Allowed {
            url: format!("ws://127.0.0.1:{port}/"),
            host: Target::Address("127.0.0.1".parse().unwrap()),
            port,
            local: true,
        };
        let ticket = queue.open_allowed("mod_a", allowed, 7).unwrap();
        let open = wait(&mut queue, |event| {
            matches!(event.event, WebSocketEvent::Open)
        });
        assert_eq!((open.owner, open.ticket, open.token), ("mod_a", ticket, 7));
        queue
            .send("mod_a", ticket, &WebSocketMessage::Text("hi".into()))
            .unwrap();
        let text = wait(&mut queue, |event| {
            matches!(event.event, WebSocketEvent::Text { .. })
        });
        assert_eq!(text.event, WebSocketEvent::Text { text: "hi".into() });
        assert_eq!(text.token, 7);
        queue.close("mod_a", ticket).unwrap();
        let closed = wait(&mut queue, |event| {
            matches!(event.event, WebSocketEvent::Closed { .. })
        });
        assert_eq!(
            closed.event,
            WebSocketEvent::Closed {
                code: 1000,
                reason: String::new()
            }
        );
        server.join().unwrap();
    }
}
