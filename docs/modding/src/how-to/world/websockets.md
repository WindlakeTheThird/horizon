# WebSockets

`host.websocket_open(url, token)` opens a long-lived `ws` or `wss` connection for a client mod without making the tick
wait. It returns a ticket at once; `Hooks::websocket_event` receives what happens on a later client tick.

## Allowing it

Declare `[native] websocket = true` in the mod's manifest (default off). This is native-only and client-only: a wasm mod
that implements `websocket_event` is refused at load, and a server refuses the call. The declaration allows public hosts
only; a request to a local address, or to a name that resolves to a local address, fails without connecting.

```toml
[native]
websocket = true
```

## Opening and answering

```rust,ignore
const SOCKET: u64 = 1;

#[mod_api::horizon_mod]
impl Hooks for MyMod {
    fn client_tick_pre(&self, host: &mut dyn ClientHost, _: &mut ClientTickPreEvent<'_>) {
        if let Err(WebSocketRefusal::TooMany) = host.websocket_open("wss://example.com/live", SOCKET) {
            // retry on a later tick
        }
    }

    fn websocket_event(&self, host: &mut dyn ClientHost, event: &mut WebsocketEventEvent<'_>) {
        if event.token != SOCKET {
            return;
        }
        match event.event {
            mod_api::WebSocketEvent::Open => {
                let _ = host.websocket_send(event.ticket, &WebSocketMessage::Text("hello".into()));
            }
            mod_api::WebSocketEvent::Text { text } => { /* a message */ }
            mod_api::WebSocketEvent::Binary { data } => { /* bytes */ }
            mod_api::WebSocketEvent::Closed { code, reason } => { /* 1000 for a local close; 1006 if it broke */ }
            mod_api::WebSocketEvent::Failed => { /* DNS, connection, TLS or upgrade failed */ }
        }
    }
}
```

| Call | Meaning |
| --- | --- |
| `host.websocket_open(url, token) -> Result<WebSocketTicket, WebSocketRefusal>` | Starts a connection and returns at once. |
| `host.websocket_send(ticket, &message) -> Result<(), WebSocketError>` | Queues a text or binary message (at most 1 MiB). |
| `host.websocket_close(ticket) -> Result<(), WebSocketError>` | Asks for a clean close; `Closed` follows. |
| `Hooks::websocket_event(host, event)` | `event.ticket`, `event.token`, `event.event`; only the opening mod hears it. |

Every connection and message is bounded: at most 4 connections per mod and 32 across all client mods, 64 queued
outgoing messages per connection, 1 MiB per message, and a 10 second connection/handshake deadline. Events arrive at the
start of a later client tick, at most 32 a tick. Refusals are `NotInMod` outside a hook, `NotPermitted` without
`[native] websocket = true` (or on a server), `InvalidUrl` for anything but an absolute `ws`/`wss` URL without a user
name or password, and `TooMany` at a connection limit. Sends return `NotFound` for an unknown/foreign ticket, `Closed`
for a closing connection, `TooLarge`, or `Busy`. The world closing drops all connections and their pending events.
