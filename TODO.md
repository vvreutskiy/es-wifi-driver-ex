# TODO

## Issues

- A panic ends in a HardFault in `__aeabi_memclr8` after the panic message. Not investigated.
- TLS: `P6=1` to a closed port hangs the module. It gave no reply in 90 s with `PY=10000` and with `PY=3000` (board, 4 of 4, 2026-12-09), so `PY` does not limit it. A good handshake takes about 0.43 s. A server handshake of about 1 KB or more also hung in older runs; the firmware source says there is no fixed handshake buffer, so that cause is not known. The driver resets the module after 10 s. Find a way to detect a closed port first.
- Scan: in 2 of about 27 board runs, `F0` sent directly after the module reset got no reply, and `scan` returned `ReadError` after the 60 s READY timeout. The cause is not known. The driver now resets the module after the 60 s ready timeout (a bus `Timeout`). A shorter scan timeout that resets the module (as `tls_connect` does), or a short wait after the reset, is still open. Spike 2026-12-09: 2 of 30 `F0` sent about 130 ms after the reset got no reply in 10 s, and a second `F0` without a reset got none in 60 s. Only a reset recovers. The good replies were 1117 to 1937 bytes. The module output buffer is 2048 bytes, and a longer reply blocks the module with no error (firmware source, not checked on the board). So a scan list longer than the buffer is a likely cause. Open: a scan timeout of about 10 s with a reset, and a command that limits the number of access points.
- A listener or bound UDP socket dropped while an MQTT or TLS call hangs: when `run` already waits in the stop sweep, it sends `P0`/`P5=0` to the wedged module (up to 10 s) before the reset. A `!started` check in `stop_servers` is the fix, but `joined_wifi` in the tests leaves `started` false, so 2 UDP tests must set it first.
- MQTT: a session dropped while its close hangs (no wedge before) holds the adapter for about 30 s (3 closes of 10 s each, then a reset). After a wedge, the close sends no command. The firmware source says that `P6=0` in MQTT mode can give an error after a disconnect that worked: send it once and do not retry.
- `stop_server` has a 10 s limit (src/server.rs). With the yield it can now drop a stuffing read, and no reset follows. The `servers` bit is then already cleared, so the driver counts too few servers.
- MQTT: `P6=1` in MQTT mode often gets no reply. Spike 2026-12-09 (raw AT, a reset before each try): 8 of 10 tries without `GT` hung for 15 s, and a gap of 0, 2 or 5 s after `GT` made no difference. So `GT` is not the cause: the earlier 10 of 10 hangs after `GT` and 4 of 4 connects without it did not repeat. Many joins also failed that day. The broker sees a TCP connect and no CONNECT. The call ends as `Timeout` after 10 s, with a reset. The cause is not known.
- MQTT: the recovery after a broker failure is not reliable (2026-12-06). After a broker restart, a publish gave `WriteError` after 1.7 s in 1 of 3 runs, with no reset; the drop then hung on 2 close timeouts and the next `mqtt_connect` gave `Timeout` after 34 s (2 resets). With a TCP echo loop, the echo stopped for 60 to 76 s, and 1 of 2 runs did not recover in 150 s. A wrong password gave `ConnectError` after 12 s with no reset in 1 of 2 runs. A possible fix (not done, by decision): reset the module after every module-side error of `S3`, `R0` and `P6=1` in an MQTT session. First capture the raw replies after a broker restart. The firmware source says that the module does not see a broker restart: a publish still gives OK, a read gives an empty OK, and there is no automatic reconnect. Only `P6=0` and then `P6=1` connect again. Each MQTT `P6=1` also takes one of 5 entries in an internal list that only a reset frees (firmware source, not checked on the board).
- Link check: after `CS` says 0, the user can call `disconnect()` before `reset` takes the lock: the driver then joins. Not timed on the board.
- A `listen` or bind future that is dropped while it waits for the `P5` reply leaves a module server with no `servers` bit.
- 2 of about 125 DNS lookups on the hostapd network gave `DnsError` after 9.95 s; the next lookup worked. Cause not known.

## Not checked on the board

- Access point: 2 or more stations and the `AT` limit (default 5 in the firmware source; it limits only the DHCP pool); an open AP; channels other than 6 and `AC=0`; lease expiry (`AL`, in hours, default 24); STA and AP at the same time beyond the one spike check (same channel 6); a server on port 80; keys longer than 15 bytes with `run_ap` (the raw spike joined with 32).
- MQTT: a login with `utc_time` never called; a TCP echo loop during a broker restart with the bus fix; a broker that refuses the topic `"` (SUBACK 0x80); an empty topic at `P6=1` (the driver sends `PM=0,es-wifi` first); `P6=0` on one slot while another slot has TCP; the largest message of 1460 bytes.
- `CA` with a second DNS server (the example sends `dns2: None`).
- TLS: two TLS connects in one run, a TLS write of 1200 bytes, TLS and UDP sockets at the same time, and a stalled TLS write.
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
