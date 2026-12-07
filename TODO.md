# TODO

## Issues

- A panic ends in a HardFault in `__aeabi_memclr8` after the panic message. Not investigated.
- TLS: `P6=1` to a closed port, or a server handshake of about 1 KB or more, hangs the module; the driver resets it after 10 s. Find a way to detect a closed port first.
- Scan: in 2 of about 27 board runs, `F0` sent directly after the module reset got no reply, and `scan` returned `ReadError` after the 60 s READY timeout. The cause is not known. The driver now resets the module after the 60 s ready timeout (a bus `Timeout`). A shorter scan timeout that resets the module (as `tls_connect` does), or a short wait after the reset, is still open.
- A listener or bound UDP socket dropped while an MQTT or TLS call hangs: when `run` already waits in the stop sweep, it sends `P0`/`P5=0` to the wedged module (up to 10 s) before the reset. A `!started` check in `stop_servers` is the fix, but `joined_wifi` in the tests leaves `started` false, so 2 UDP tests must set it first.
- MQTT: a session dropped while its close hangs (no wedge before) holds the adapter for about 30 s (3 closes of 10 s each, then a reset). After a wedge, the close sends no command.
- `stop_server` has a 10 s limit (src/server.rs). With the yield it can now drop a stuffing read, and no reset follows. The `servers` bit is then already cleared, so the driver counts too few servers.
- The data loop of `Pins::read` has no yield and no `ready_timeout` check (bounded by the 8 KB cap). A firmware that sends stuffing in the middle of a reply now gets `Timeout` after about 20 ms, not after the ready timeout, and the driver resets the module.
- MQTT: after `utc_time()` (`GT`), `mqtt_connect` hung at `P6=1` in 10 of 10 board runs. `network_info()` then `utc_time()` then connect worked in 1 of 3. The broker saw a TCP connect and no CONNECT. The call ends as `Timeout` after 10 s, with a reset. `network_info()` before the connect worked (4 of 4). The cause is not known. Find it, or send a command that undoes the effect of `GT`.
- MQTT: the recovery after a broker failure is not reliable (2026-12-06). After a broker restart, a publish gave `WriteError` after 1.7 s in 1 of 3 runs, with no reset; the drop then hung on 2 close timeouts and the next `mqtt_connect` gave `Timeout` after 34 s (2 resets). With a TCP echo loop, the echo stopped for 60 to 76 s, and 1 of 2 runs did not recover in 150 s. A wrong password gave `ConnectError` after 12 s with no reset in 1 of 2 runs. A possible fix (not done, by decision): reset the module after every module-side error of `S3`, `R0` and `P6=1` in an MQTT session. First capture the raw replies after a broker restart.
- A bus timeout during the join shows as `Join(InvalidSsid)` (the `CB` and `C1` errors map to it). Seen once on the board after the MCU was halted while the module was joined.
- Link check: after `CS` says 0, the user can call `disconnect()` before `reset` takes the lock: the driver then joins. Not timed on the board.
- `R2=100` stays on the slot, so a TCP socket that later takes the slot reads with a 100 ms timeout (src/tcp.rs never sends R2; consider sending R2 in TCP connect).
- An RST that comes after the board read data gave `Ok(0)` once (172 ms), then the next `read` waited (no `Ok(0)` in 5 s) (board, 2026-12-07, one run). The rule is not known. Not reproduced in 3 raw-AT runs (2026-12-07): `R0` was always an empty OK.
- A `listen` or bind future that is dropped while it waits for the `P5` reply leaves a module server with no `servers` bit.
- 2 of about 125 DNS lookups on the hostapd network gave `DnsError` after 9.95 s; the next lookup worked. Cause not known.

## Not checked on the board

- Access point: 2 or more stations and the `AT` limit (default 4); an open AP; channels other than 6 and `AC=0`; lease expiry (`AL`); STA and AP at the same time beyond the one spike check (same channel 6); a server on port 80; keys longer than 15 bytes with `run_ap` (the raw spike joined with 32).
- MQTT: a login with `utc_time` never called; a TCP echo loop during a broker restart with the bus fix; a broker that refuses the topic `"` (SUBACK 0x80); an empty topic at `P6=1` (the driver sends `PM=0,es-wifi` first); `P6=0` on one slot while another slot has TCP; the largest message of 1460 bytes.
- `CA` with a second DNS server (the example sends `dns2: None`).
- TLS: whether a full firmware re-flash with the Inventek updater clears certificate sets 0 to 2 (check with `PE=0`..`PE=2`: `1,1,1` is empty), two TLS connects in one run, a TLS write of 1200 bytes, TLS and UDP sockets at the same time, and a stalled TLS write.
- UDP: datagrams of 1461 to 1471 bytes (`R1=1472` fails, `R1=1460` works), all 4 slots in use, two bound UDP sockets at the same time, and what the open UDP sockets do after `rejoin` or a reset.
- `P6=0` for a UDP client dropped after `disconnect()`: if the module replies ERROR, `run` retries 3 times, then resets and rejoins.
- UDP example: the loop that binds again after a failed bind or receive (does it leak a slot or give `OpenError`?), and that the 128 bytes sent back for a 1000-byte datagram equal the first 128 bytes of it.
- DNS: the `D0` time when no DNS server answers, and a 64-character host name.
- `system_settings` (`Z?`) while joined. Log it in the client example and compare it with the capture (the capture was made when the module was not joined).
- The reply of `S3` after a module reset, a DNS lookup that takes longer than a short `PY`, and the effect of `PY` on the TLS handshake (the driver sends 10 s before it).
- A join with WEP.
- Scan: an SSID that is not ASCII (a name that is not UTF-8 is skipped), the `F1`, `F2` and `F4` filters, and the 8 KB read cap.
- Ping: a ping while a socket is open. The first ping to a live host timed out twice in 1 of 6 board runs (the request left the module about 0.95 s late; maybe the ARP lookup). `ping` says so in its doc.
- `CC`: the raw reply bytes after `CD`.
- End of stream (`Ok(0)` after a FIN) on a TLS socket and on a client of a listener (the board check was a plain TCP client).
- `connect` after `rejoin()` with the fix of commit 704044c.
