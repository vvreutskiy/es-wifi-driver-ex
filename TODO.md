# TODO

## Issues

### Other issues
- The `C2` command string (the password) in `join` and the `A2` command string (the AP key) in `start_ap` are on the stack and are not cleared.
- A panic ends in a HardFault in `__aeabi_memclr8` after the panic message. Not investigated.
- The Wi-Fi join often failed 2 or 3 times before it worked. A failed join takes about 20 s with `CB=2` (board: 6 to 10 s per try). The read path fixes of 2026-12-06 (stuffing, ready pin wait) may have removed this: the last 4 board runs joined at the first try. Counted with commit 49ed487 (2026-12-06): 3 failures in 12 starts, in 2 of the starts, always `Join(UnableToAssociate)`, 8 to 17 s each; the joins took 3.5 to 17.6 s. So the stuffing fix did not remove it. No count on the old commit. With commit 40c8fab (2026-12-07): the first join after a reset failed in 5 of 11 joins (12 to 17 s, then the next try worked). The cause can be the access point.
- UDP `receive_into` has no timeout and its future must not be dropped. Add a receive with a timeout that ends between two `R0` commands.
- A read on a closed client returns `ReadError`, not `Ok(0)`.
- 4 servers at the same time make `S3` time out on all sockets (board, 2026-12-07: about 9.9 s, then `-1 ERROR`). 3 servers work. `listen` does not stop a 4th server.
- `parser::atoi_u8` overflows for values above 255 and panics in debug builds (used by `ip_addr` in the join and connect reply parsers).
- TLS: the module sends no SNI and checks no host name; P-384 and RSA servers fail (C3.5.2.7).
- TLS: `P6=1` to a closed port, or a server handshake of about 1 KB or more, hangs the module; the driver resets it after 10 s. Find a way to detect a closed port first.
- Example: regenerate the certificates in `examples/stm32l4-discovery-kit/tls` with `-days 3650` (`openssl req -x509 ... -days 3650`) because the dummy ones expire on 2027-01-05, write them once with `TLS_WRITE_CERTS=1`, and test an expired server certificate (does the module check the dates?).
- `PG` writes flash on each call. A same-content rewrite on set 3 answers `Match` (checked on the board), but it is not known whether it skips the write.
- `PG` of a PEM between 1709 and 1841 bytes is not tested: 1708 works, 1842 hangs the module. `MAX_PEM` is 1708.
- A TLS or TCP socket after `rejoin` or a reset gives `WriteError`, `ReadError` or (for a write that gets `-1` + `ERROR`) `Timeout`. Drop it: the drop sends no command, because the module has forgotten the slot.
- Scan: in 2 of about 27 board runs, `F0` sent directly after the module reset got no reply, and `scan` returned `ReadError` after the 60 s READY timeout. The cause is not known. If it occurs again, add a scan timeout that resets the module (as `tls_connect` does), or wait a short time after the reset.
- A stalled write locks the adapter for up to the write timeout (30 s at most): other sockets, DNS and the close in `run` wait.
- MQTT: the `PM=4` command string (the password) is on the stack and is not cleared, like the `C2` string.
- MQTT: a dropped session that hangs holds the adapter for about 30 s (3 closes of 10 s each, then a reset).
- `Pins::read_prompt` (src/bus.rs) has no timeout and no yield: a module that stuffs after a reset holds the executor.
- `stop_server` has a 10 s limit (src/server.rs). With the yield it can now drop a stuffing read, and no reset follows.
- After `wedged()`, a pending close can make 3 tries of 10 s on the dead module before the reset. Free the slot without commands when `!adapter.started`.
- `wedged()` and `rejoin()` use `send().await`: when the channel is full and `run` has returned, they wait for ever, and an MQTT or TLS call never returns `Timeout`. Make `Rejoin` a pending flag and use `try_send`.
- The data loop of `Pins::read` has no yield and no `ready_timeout` check (bounded by the 8 KB cap). A firmware that sends stuffing in the middle of a reply now gets `Timeout` after about 20 ms, not after the ready timeout.
- MQTT: an empty message is lost (`R0` gives the same reply as for no message).
- MQTT: after `utc_time()` (`GT`), `mqtt_connect` hung at `P6=1` in 10 of 10 board runs (7 of 7 before the bus fix, 3 of 3 after it). `network_info()` then `utc_time()` then connect worked in 1 of 3. The broker saw a TCP connect and no CONNECT. The call ends as `Timeout` after 10 s, with a reset. `network_info()` before the connect worked (4 of 4). The cause is not known. Find it, or send a command that undoes the effect of `GT`.
- MQTT: the broker sees SUBSCRIBEs to the topic `"` when there is no topic, and the same SUBSCRIBE up to 3 times when there are fewer than 3 topics. The module has no clear for a topic. A module reset between sessions sends only the set indexes (checked on the board), but costs 3.5 to 10.5 s.
- MQTT: the recovery after a broker failure is not reliable (re-check of commit 6d9b66d, 2026-12-06). After a broker restart, a publish gave `WriteError` after 1.7 s in 1 of 3 runs, with no reset; the drop then hung on 2 close timeouts and the next `mqtt_connect` gave `Timeout` after 34 s (2 resets). With a TCP echo loop, the echo stopped for 60 to 76 s, the MQTT `Timeout` came after 69 s (the 10 s timer starts after the adapter lock), and 1 of 2 runs did not recover in 150 s. A wrong password gave `ConnectError` after 12 s with no reset in 1 of 2 runs. A possible fix (not done, by decision): reset the module after every module-side error of `S3`, `R0` and `P6=1` in an MQTT session. First capture the raw replies after a broker restart.

### Verify on hardware
- Access point, checked on the board with `run_ap` (2026-12-07): see README. Not checked: 2 or more stations and the `AT` limit (default 4); an open AP; channels other than 6 and `AC=0`; lease expiry (`AL`); STA and AP at the same time beyond the one spike check (same channel 6); a server on port 80; keys longer than 15 bytes with `run_ap` (the raw spike joined with 32).
- MQTT, checked on the board (2026-12-06, firmware C3.5.2.7, commit 1f7074b with temporary test code, and the fix of this commit):
  - V1 connect: 3.1 s, CONNECT and SUBSCRIBE `es/in`, publish and receive in order, a second connect gives `OpenError`, a drop sends UNSUBSCRIBE and DISCONNECT, a TCP echo after it (90 ms). It passed only with the old empty `PM=1,<i>,` skipped (it subscribed to the topic `2`): fixed here.
  - V2 login: CONNACK 0, publish and receive work. V3 wrong password: CONNACK 5, `Timeout` after 10.0 s, a reset, a TCP echo 3.5 s later.
  - V4 broker stopped: `Timeout` after 10.0 s, a reset, a TCP echo. After the broker start, connect 308 ms.
  - V5 `keep_alive_secs` 60 and 90 s idle: PINGREQ at +60 s, publish and receive work. `keep_alive_secs` 0: no PINGREQ in 70 s.
  - V6 broker restart: `Timeout` after 10000 ms with the bus fix (60010 ms before it), one reset, a new session in 9.3 s with the join.
  - V7 MQTT loop (60 rounds) with a TCP echo loop (60 echoes): 0 errors. V7b with a broker restart: the TCP echo stopped for about 65 s (before the bus fix; not measured again).
  - Re-check of commit 6d9b66d (the committed code, no driver edit): V1 passes (SUBSCRIBE `es/in` 3 times, every message once, TCP echo 91 ms); three sessions in one run pass (no old topic stays; with no topic only `"`); auth on 1884 passes; sizes as before (2000 bytes: `Timeout` and a reset). Broker restart: 2 of 3 runs give `Timeout` after 10.0 s and one reset; see the issue about the recovery. The connect time was 3.4 to 32 s (it can include the wait for the join). A 1200-byte publish took 3104 ms in one run (245 ms before); not explained.
  - V8 sizes: publish 1200 bytes OK (245 ms), receive 1400 bytes OK, empty poll 111 ms, 2000 bytes: `Timeout` after 10000 ms, a reset (not `ReadError`; `ReadError` is not seen on the board).
  - V9 `["es/in", "es/in2"]`: 2 SUBSCRIBEs. `[]`: no message, publish and TCP echo work. V10: 0 secrets in 112 files. V11: tree clean.
  - Clear spike: no `PM=1` command clears an index. `PM=1,<i>,"` stores `"`. A copy of topic 0 gives one message and 3 SUBSCRIBEs. A module reset between sessions gives only the set indexes.
  - Bus fix: speed is the same (TCP 1000 bytes about 490 ms, MQTT publish about 230 ms).
  - Not checked on the board: the final code of this commit (copy of topic 0, `"` for no topic), a login with `utc_time` never called, V7b with the bus fix, and a broker that refuses the topic `"` (SUBACK 0x80).
- MQTT, guesses not checked: an empty topic at `P6=1` (the driver sends `PM=0,es-wifi` first), a publish to a topic with `+` or `#` (the driver refuses it, because it can make the broker drop the client), `P6=0` on one slot while another slot has TCP, and the largest message of 1460 bytes (20 bytes are checked).
- Static IP DNS, checked on the board (2026-12-06): with `dns2: None`, 4 of 90 lookups failed (`DnsError` after 10 s, at random positions; the next lookup worked each time). DHCP: 0 of 80. Static with `dns2` 8.8.8.8: 0 of 60; with `dns2` 192.168.100.1: 1 of 60 (a fast `DnsError` after 14 ms, not explained). tcpdump: the module sends one query to `dns1` and, with `CA=0.0.0.0`, a broadcast to 0.0.0.0:53 at the same time; no retransmit. The first lookup after the join worked in 12 of 12 runs, so it is not an ARP effect. The driver does not retry (a retry holds the adapter lock up to 20 s): set `dns2` or retry in the app.
- A bus timeout during the join shows as `Join(InvalidSsid)` (the `CB=2` and `C1` errors map to it). Seen once on the board after the MCU was halted while the module was joined: the first `scan` gave `ReadError` after 60 s, then `InvalidSsid`, then the driver reset the module and worked.
- Network info and static IP, checked on the board with commit 61ac11a (2026-12-06): DHCP `network_info`, `mac` equals the ARP MAC, a static join with TCP echo and ping, `rejoin` keeps the static IP, `0.0.0.0` gives `Join(InvalidIpConfig)`, back to DHCP after a static run, and no PSK in any log (also at trace level). The other board checks are in the README. `CA` with a second DNS server is not checked on the board (the example sends `dns2: None`). `network_info` before the join through the public API and the log of a bus error are covered by host tests and the spike only.
- TLS, checked on the board (2026-12-06): a verified connect and echo, plain TCP and UDP on the same slots after it, a wrong CA gives `ConnectError`, a wrong name passes, a closed port gives `Timeout` after 10 s and the module rejoins, an odd-length `PG` transfer, and a 1708-byte PEM.
- TLS, not checked: whether a full firmware re-flash with the Inventek updater clears certificate sets 0 to 2 (check with `PE=0`..`PE=2`: `1,1,1` is empty), two TLS connects in one run, a TLS write of 1200 bytes, and TLS and UDP sockets at the same time.
- UDP, not checked: datagrams of 1461 to 1471 bytes (`R1=1472` fails, `R1=1460` works), all 4 slots in use, a TCP listener and a UDP bound socket together, and what the open UDP sockets do after `rejoin` or a reset.
- UDP: a second connected socket with the same remote port fails in the module and can block it (checked on the board). The driver refuses it (`ConnectError`). A dropped client keeps its port until `run` has closed it, so a new client to the same remote port directly after a drop also gets `ConnectError` (about 1 ms, 5 of 5 on the board, also on the old code). The app must retry after a short wait.
- Slot and close fixes and the 0x15 0x15 read fix, checked on the board with commit 49ed487 (2026-12-06): 20 of 20 TCP echoes with 0x15 0x15 at even and odd offsets equal (9772 bytes, up to 1460 bytes, a pair at the 1024 split), 6 of 6 DNS lookups; with 4 slots in use, `connect`, `tls_connect` and `listen` give `OpenError` in less than 1 ms and the 4 sockets still echo; a reconnect after a drop takes 54 to 56 ms; a burst of 4 drops frees all slots in about 230 ms; MQTT drop and connect again in 247 ms. A full control channel (a lost wake) cannot be made with the public API: only host tests cover it.
- `R2=100` stays on the slot, so a TCP socket that later takes the slot reads with a 100 ms timeout (src/tcp.rs never sends R2; consider sending R2 in TCP connect).
- `P6=0` for a UDP client dropped after `disconnect()`: if the module replies ERROR, `run` retries 3 times, then resets and rejoins.
- Two bound UDP sockets at the same time.
- UDP example, not checked: the loop that binds again after a failed bind or receive (does it leak a slot or give `OpenError`?), and that the 128 bytes sent back for a 1000-byte datagram equal the first 128 bytes of it (the board run checked only the length).
- Not checked: the `D0` time when no DNS server answers, and a 64-character host name.
- `CS`, `CR` and `CD` work on the board (checked 2026-12-05): connected gives `true` and an RSSI of -62 dB, `CD` gives `Ok`, then `false` and `None`, and `rejoin` joins again.
- Not checked: `system_settings` (`Z?`) on the board while joined. Log it in the client example and compare it with the capture (the capture was made when the module was not joined).
- Write timeout and UTC time, checked on the board (2026-12-06 spike with temporary firmware, not with the final driver code): a stalled `S3` replies `-1` + `ERROR` after `PY` + 0.1 to 0.2 s, and every later `S3` on that slot fails at once. `PY` is global, survives `P0` and `P6`, and a module reset restores 10000. `PY` is also the TCP connect timeout (dead host: 9963 ms at 10000, 2007 ms at 2000). `GT` is the uptime in seconds before the join and UTC right after it, and the module keeps it after `CD`. `S2` is per slot too, but it has no effect: the driver does not send it.
- Write timeout and UTC time, checked on the board with commit e314ef4 (2026-12-06): `utc_time` between two PC clock readings; a 1 s write timeout gives `Timeout` after 1189 ms and the default after 10139 ms, then other sockets work; connect retries come 10.09 s apart (`PY=10000` before `P6=1`); `D0` and an empty TCP `R0` work with `PY=100` and `PY=1`; UDP echo after a TCP write with `PY=100`; an accepted socket with a 2 s timeout; after `rejoin` the driver sends `PY` again (a 2 s stall took 2184 ms).
- TCP keep-alive for client sockets, not checked: the driver sends `PK=1,3000` only for the server (src/server.rs). A peer that goes away without FIN or RST (for example, a pulled cable) makes a write stall for the full `PY` time. Check on the board if `PK` on a client socket makes that write fail sooner, and if `PK` is per slot or global. The `PK` range in the manual is not verified.
- `S3` after a peer close (FIN or RST) answers `-1` + `ERROR` in about 16 ms, so `write` returns `Timeout` for a closed connection too. `R0` after a FIN gives `ReadError`; after an RST it returns no data and the read loop polls every 25 ms.
- Not checked: the reply of `S3` after a module reset, a DNS lookup that takes longer than a short `PY`, the effect of `PY` on the TLS handshake (the driver sends 10 s before it, as before), and a stalled TLS write.
- Scan and ping, checked on the board (2026-12-06): `F0` before the join and after a failed join, 10 to 23 access points in a reply of up to 1877 bytes, an empty scan, `T0` to a live host, to a dead address (`Timeout` after about 1 s) and before the join (`ERROR`), and `C3` 0 to 5 on a WPA2 AES network.
- Driver scan and ping, checked on the board with commit 4e4a519 (2026-12-06): `scan` before the join (10 access points in about 2.4 s), after a wrong-PSK join failure, after `disconnect`, and while a TCP socket is open; `ping` to a live host (2 ms, one echo request in tcpdump) and to two dead addresses (`Timeout` after 1.03 s, then the module works); `Security` 3 and 4 join, 0, 1, 2 and 5 give `Join(UnableToAssociate)`.
- Not checked: a join with WEP. `Security::Open` joined an open hostapd access point in 1.1 s (2026-12-07).
- Bus drain, checked on the board (2026-12-06): with a temporary 256-byte scan buffer, `scan` returned the 2 or 3 access points of the complete lines, and the next commands (join, DNS, ping, TCP, UDP and TLS echo) got clean replies. The 8 KB cap is not checked on the board.
- Not checked: a scan with a non-ASCII SSID (a name that is not UTF-8 is skipped), a ping while a socket is open, and the `F1`, `F2` and `F4` filters.
- Not checked: the first ping to a live host timed out twice in 1 of 6 board runs (the request left the module about 0.95 s late; maybe the ARP lookup). The next pings worked. `ping` says so in its doc.
- `CC` auto-connect, checked on the board (2026-12-07): `CC=2` and `CC=3` do not join again after `CD` (45 s), a reset clears `CC`, and a join after `CC=2` works with no double join. Not checked: the raw reply bytes after `CD`. A TCP socket survives `CD` and a manual `C0` with the same IP address.
- TLS insecure, link check, join retries and auto-connect, checked on the board with commit 40c8fab (2026-12-07, release build, `CD` sent by a wrapper bus as the link loss):
  - `tls_connect_insecure` sends `P9=0` and no `PF`: it connects to the good server (346 ms) and to a self-signed server (376 ms), and the echo works. After it, `tls_connect` to the self-signed server gives `ConnectError` in 316 ms, and to the good server it works.
  - Link check at 5 s, 5 rounds: the driver saw `CS` 0 after 2.1 to 4.4 s and was joined again after 5.9 to 7.8 s (25.8 and 36.8 s when the first join failed and the next check joined). A TCP echo works after each rejoin. The drop of the old socket sends no `P6=0` and no extra reset.
  - After `disconnect()`, no command in 3 checks; `rejoin()` joins in 5.2 s.
  - `set_join_retries` 1, 5, 0, 255 send `CB=1`, `CB=5`, `CB=1`, `CB=10`. A wrong SSID: `run` returns `Join(UnableToAssociate)` after 14.4 s (1 try) and 42.5 s (5 tries).
  - `set_auto_connect(true)` sends `CC=2` after `CB` at each join; `C?` shows 2.
  - TCP, DNS and MQTT work after a rejoin.
- Link check: a `CS` that fails on the bus (60 s ready timeout, adapter lock held) repeats at each check and never resets the module.
- Real access point loss, checked on the board with hostapd on opi5 (one key type, WPA2 CCMP; 2026-12-07, link check 10 s):
  - `C3=4` and `C3=3` join. An NM hotspot does not work: NM always sets two key types, and the module ends the 4-way handshake (deauth reason 17).
  - The check saw `CS=0` 1.2 to 9.9 s after the loss. The driver joined again 10.5 s later (8.8 s after the access point came back).
  - Access point away 80 s: failed joins of 21.1 s each (`CB=2`), `run` did not return, and the join worked 3.0 s after the access point came back. TCP, UDP and DNS work after each rejoin.
  - `connect` during the loss gives `ConnectError` after exactly 60 s, because the time includes the wait for the join.
  - `CC=2` on a real loss (hostapd stopped for 3, 12 and 30 s): the module did not join again by itself (`CS` stayed 0). Old sockets end (TCP write `Timeout`, UDP `SocketClosed`).
  - `disconnect()` during a failed join waits for it (9.2 s). Then no join in 45 s with the access point back, and `rejoin()` joins in 3.4 s. An app that calls `disconnect()` when `link_up` is false got no join (3 of 3).
  - `utc_time` without internet gives `None` after about 9 s.
  - A TCP peer gone without FIN: `write` gives `Ok` at once, then `Ok` after the 5 s write timeout. `read` gives nothing for 60 s and no error. After the network is back, the old socket echoes within 7 s.
  - 2 of about 125 DNS lookups gave `DnsError` after 9.95 s. The next lookup worked. Cause not known.
  - An SSID with a comma (`es,ht`) joined, but the join parser failed: `run` reset and joined again in a loop. Fixed: the parser takes the IP from the end of the line. Board: 3 joins of `es,ht`, no reset loop, TCP echo works (the raw reply was not captured).
- Link check: after `CS` says 0, the user can call `disconnect()` before `reset` takes the lock: the driver then joins.

## Improvements

From the review of the Zephyr `eswifi` driver and ST `es_wifi.c` (2026-12-05), ranked:

- Reset the module when it sends data without end (ST `es_wifi_io.c`). Today `Pins::read` drops the bytes that do not fit and returns `Timeout` after 8 KB of dropped bytes. The module is not reset.
- Check the reply structure for read data. `command_ok` fails when the word `ERROR` is anywhere in the reply, so a data reply that contains it can fail by mistake.
- End of stream on read. After a module error on `R0` (reply `-1`), close the socket and return `Ok(0)`. This also fixes the "read on a closed client" issue.
- Reject a carriage return character in the SSID and the password in `join`. It would inject a command. Zephyr has the same gap.

- Make `Bus::reset` return an error instead of a panic when a reset or wakeup pin fails.
