Test-only TLS material for `managed/notices.rs` tests: a CA and a server certificate for
`127.0.0.1`, valid until 2126, so a NATS-over-WebSocket stand-in can serve real `wss://`.
The server key is public on purpose and protects nothing. The CA key was discarded.
