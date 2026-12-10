# Module limits

Most notes come from checks on a B-L475E-IOT01A board (module firmware
C3.5.2.7). Each section tells what we checked. The README has a short list.

## Feature notes

* TCP server: `EsWifi::listen` and `EsWifiListener::accept`, one client at a time. Up to 6 other clients wait in a queue (`P8=6`, the value of the driver). Several clients on one port at the same time are not possible (see Server limits)
* UDP, IPv4 only: `embedded_nal_async::UdpStack`, with connected and bound sockets and datagrams of 1 to 1460 bytes. Use `UdpStack::connect(&network, ..)`: `network.connect(..)` is TCP. `receive_timeout` waits at most a given time and returns `Ok(None)` when no datagram came in that time; it ends between two asks of about 0.13 s. Do not use `with_timeout` around a receive. A dropped client keeps its port until `run` has closed it: a new client to the same remote port directly after the drop gets `ConnectError` (about 1 ms, board), so retry after a short wait
* TLS client, IPv4 only: `EsWifi::set_tls_credentials` and `EsWifi::tls_connect`. The module checks the server against one CA (see TLS limits). `EsWifi::tls_connect_insecure` does not check the server
* Link status, signal strength and disconnect: `EsWifi::link_up`, `EsWifi::rssi`, `EsWifi::disconnect` and `EsWifi::rejoin`. `run` checks the link by itself every 30 s (`EsWifi::set_link_check`). Poll `link_up` and call `rejoin` only when the check is off: with it on, that can give two resets. `rejoin` returns at once; two calls before the reset give one reset
* Wi-Fi scan: `EsWifi::scan` (command `F0`), `EsWifi::scan_channel` for one channel, 1 to 11 (`F3`, then `F0`, then `F3=0`), and `EsWifi::scan_all_channels` for channels 1 to 11 in one call (about 3 s). It returns the 10 strongest access points, also before the join
* Write timeout: `EsWifi::set_write_timeout` (default for new sockets) and `EsWifiSocket::set_write_timeout` (command `PY`), 1 ms to 30 s, default 10 s
* MAC address and IP settings: `EsWifi::mac` (command `Z5`) and `EsWifi::network_info` (command `C?`). Both work before the join
* End of stream: `read` returns `Ok(0)` after the peer closed (FIN), once all data is read. After an RST, `read` returns `Ok(0)` once a write has failed with `SocketClosed` (board, 3 of 3). When `write` came first after a FIN, that write works and only the next write fails (board). An RST with no write after it cannot be seen: the module gives an empty reply until `P6=0` (`PK` does not help, board), and the data is lost. Use a read timeout in the app. Drop the socket after `Ok(0)` (checked on a TCP client)

## Security types

`EsWifi::run(ssid, psk, security, ip_config)` sends the `Security` value as `C3`. The module takes 0 to 5 and rejects other values. Checked on the board (firmware C3.5.2.7) against a WPA2 AES network:

* `Wpa2` (3) and `WpaWpa2` (4) join.
* `Open` (0), `Wep` (1), `Wpa` (2) and `Wpa2Tkip` (5) do not join this network. The join fails after 0.02 to 8.4 s and `run` returns `Join(UnableToAssociate)`.
* A join with `Open` works on an open hostapd access point. `Open` does not send the password. A join with `Wep` on a WEP network is not checked. The driver does not check the WEP key format.

## Join and reconnect

* `run` returns `Join(InvalidSsid)` for an SSID that is not 1 to 32 bytes or has a control byte (CR, LF), and `Join(InvalidPassword)` for a password of more than 64 bytes or with a control byte (not for `Open`). It sends nothing and does not reset the module. A control byte would end the command and start another one. The driver does not check the WPA minimum of 8 bytes.
* `set_join_retries` sets `CB`. The module takes 1 to 10 and gives an error for 0 and 11, so the driver cuts the value to that range. The module default is 3 (the manual says 0 to 10 and 5; the board differs). The driver sends 2 by default. A failed try takes 6 to 10 s (a wrong SSID is slower): a failed join takes about 20 s with 2 tries, and about 42 s with 5.
* `run` checks the link every 30 s (`set_link_check`, `None` turns it off; call it before `run`). It sends `CS` only when the network is joined, so there is no check after `disconnect`. When the module says "not connected", `run` resets the module and joins again. All sockets end. A `CS` that fails is not "not connected", but a bus `Timeout` of `CS` resets the module.
* A bus `Timeout` after `disconnect` resets the module and joins again.
* A failed first join returns the error from `run`. After that, a failed join (after `rejoin`, a lost link, 3 failed closes, a server stop with no reply or an MQTT close with no reply) does not return when the link check is on: `run` tries again at each check, as long as the access point is away. With the check off, the error returns as before. A bus failure always returns. A call to `disconnect` stops the retries until `rejoin`.
* A failed join holds the adapter lock for about 20 s. While the access point is away, the lock is busy for that time at each check. `connect`, `tls_connect` and `listen` wait without an error until a join works, and `scan` waits for the join try to end.
* `set_auto_connect` sends `CC=2` at each join, after `CB` and before `C1`. The values of the module are: 0 off, 1 join at power-up and reset (needs `Z1`, so nothing in RAM: not used), 2 auto-reconnect, 3 both. `CC` is in RAM only, and a reset clears it. The driver never sends `Z1`.
* Checked on the board: `CC=2` does not make the module join again after `CD`, the driver join after it works, and there is no double join. On a real loss of the access point (hostapd on opi5, link check 10 s), the module did not join again by itself. The link check saw the loss in 1 to 10 s, and the driver joined again about 10 s later. While the access point was away, each failed join took about 21 s (`CB=2`), and `run` did not return. If the module joins again before the next link check, `CS` says connected and the driver does nothing: the old sockets work when the IP address is the same, and fail when it is not. Drop sockets on errors.
* A TCP socket stays in the module after `CD` and a new join with the same IP address, but the driver treats all sockets as ended.
* A TLS or TCP socket after `rejoin` or a reset gives `WriteError`, `ReadError`, `SocketClosed` or `Ok(0)` on read. Drop it: the drop sends no command, because the module has forgotten the slot.
* On a home access point the join often failed 1 or 2 times before it worked (`Join(UnableToAssociate)`, 8 to 17 s per try; the first join after a reset in 5 of 11 runs). On a hostapd access point every join worked at the first try.
* The module resets only its MCU on the RESET pin, not the Wi-Fi chip (firmware source). After a USB power cycle, 10 of 10 MQTT connects worked; before it, 8 of 10 hung, with a RESET-pin reset before each try in both runs (board, 2026-12-09). The driver sends `ZP=4,0` (reset of the Wi-Fi chip, RAM only, about 260 ms) after each reset, before the join; it was safe on the board (13 of 13 OK, then join, MQTT, TLS and scan worked). If MQTT connects or joins still fail again and again, power-cycle the board.

## Access point mode

`EsWifi::run_ap(ApConfig { ssid, key, channel })` is like `run`, but the module is an access point. Checked on the board (firmware C3.5.2.7, one station, WPA2, channel 6): the start, 10 TCP echoes, a second client in the queue, 70 s with the link check, `disconnect`, `rejoin`, and the change to station mode.

* The module has the IP address 192.168.10.1/24. The first station gets 192.168.10.100 by DHCP.
* All settings are in RAM only. The driver sends them at each start and never sends `Z1`. It sends no command that writes flash.
* TCP server, TCP client, UDP server and UDP client work with the same calls as in station mode.
* A station joins in 3 to 20 s.
* `disconnect` sends `AE` (about 280 ms). A station and a client get no message: a station shows "connected" for about 30 s. After `AE`, a live server keeps its client in the module. `rejoin` resets the module and starts the access point again.
* The link check sends no `CS` in AP mode, because `CS` is 0 when only the access point is on. `link_up` gives `Ok(false)`.
* A wedge, a `rejoin`, 3 failed closes, a server stop with no reply and an MQTT close with no reply reset the module and start the access point again. Every station must join again.
* `dns` returns `DnsError`. `utc_time` has no time (not checked). `network_info` shows the SSID `!DIRECTCONNECT` and 192.168.10.1. `scan` works (about 2.6 s).
* To change to station mode, drop the `run_ap` future when no close is pending, then call `run`. `run` resets the module first.
* The driver sends `MS=1`, so the module sends no station join message. The driver does not report stations. `AR` gives the connected stations, and `AA` is only the DHCP list.
* `[TCP SVR] Accepted` messages come as before.
* Limits: WPA2 only. The SSID is 1 to 32 bytes. The key is 8 to 32 bytes. The channel is 1 to 11: with the default country `ww`, the module answers `ERROR` to `AC=12` and `AC=13` (board, firmware C3.5.2.7), so the driver refuses them. Only printable ASCII, and no comma: the module drops non-ASCII bytes of the SSID, gives an error for a comma in the SSID, and cuts a key at a comma without an error. `run_ap` returns `Join(InvalidApConfig)` for another value, and sends nothing.
* `A?` shows the key in plain text. The driver never sends `A?`, and never logs the key. `ApConfig` has no `Debug`. The `A2` command string is cleared after the send (best effort: a copy made by a move usually stays, and a dropped future skips the clear).

## Scan and ping

* `scan` works as soon as `run` has reset the module: before the join, after a failed join, and after `disconnect`. A scan takes about 2 s and holds the adapter lock. The order of the access points changes from scan to scan.
* A reply of the module must fit in its output buffer: about 2039 bytes for the reply text. A longer reply sends 0 bytes, and the module stays blocked until a reset (firmware source). No setting limits the number of access points, and the module does not cut the reply. Scan replies were up to 1937 bytes on the board (19 access points). A full ring of 20 is about 2037 to 2040 bytes, so 2 long SSIDs make a scan fail. Spike 2026-12-10, about 25 access points in range, each scan directly after a reset: a plain `F0` hung in 10 of 30 (the good replies were 1724 to 2037 bytes), and `F3=1` then `F0` hung in 0 of 30 (431 to 777 bytes, about 0.25 s). The largest good reply was 2037 bytes. Use `scan_channel` (channels 1 to 11) or `scan_all_channels` when many access points are in range. Board test 2026-12-10: `scan_channel` on channels with 1 to 7 access points worked 30 of 30 in 194 to 306 ms, with no hang, and every access point was on the asked channel. A plain scan after it showed several channels, so `F3=0` works. On channels 12 and 13 (and 14 in an earlier spike), the module did not filter: the full reply came back in about 2 s, the driver returned an empty list, and 5 of 14 calls gave `Timeout`. The cause is the country setting (firmware source): the default is `ww` (world, from NVRAM), and with `ww` the Wi-Fi chip refuses a scan on 12, 13 and 14, so the module falls back to a full scan. `scan_channel` now refuses these channels. `F3` only checks the number against the module list (1 to 14) and stores it: OK in about 6 ms means "stored", not "accepted by the radio" (firmware source). `CN` reads the country, and `CN=<code>` sets it (CA, FR, US, JP and the `/0` variants only; `ww` cannot be set). US is channels 1 to 11, FR 1 to 13, JP 1 to 14. The driver never sends `CN` (firmware source). A valid channel with no access point (5 and 8 here) filters: 10 of 10 scans took 169 to 209 ms with 0 to 3 rows. The rows from other channels are mostly from the channels next to the asked one (3 and 4 for 1 and 6). They are real access points on those channels: the channel of a row is the own channel of the access point (beacon DS Parameter Set, HT Operation as fallback), not the tuned channel, and a dwell also decodes beacons of channels about 2 away (firmware source). They are not stale rows from the last scan: `#001` was on the asked channel in 19 of 20 scans, and the foreign rows were at `#002` to `#005`. A loop of `F3=<ch>` and `F0` over channels 1 to 11 is safe: 0.2 to 0.3 s and a few rows each; `F3=0` at the end is harmless (firmware source). `scan_all_channels` does this loop (not checked on the board). The ring and the BSSID de-duplication of the module are cleared for each `F0` (firmware source). No `F0` hung in more than 60 scans that day, also not 9 full scans (up to 1943 bytes). 2 of 30 scans directly after a reset got no reply in an earlier spike; `scan` then returns `Timeout` after 10 s, and the driver resets the module.
* The module keeps the scan results in a ring of a fixed size: 10 in one build, about 20 on this board (15 to 19 unique access points seen), with the same version string. A scan with exactly a multiple of the ring size can print no lines, so an empty `scan` result does not always mean that no access point is in range (firmware source). The `#nnn` number is a line number, not an index.
* `ping` waits for the join. A ping to a host that does not answer returns `Timeout` after about 1 s. The first ping to a host can time out once: ping again.

## Network info and static IP

Checked on the board (firmware C3.5.2.7):

* A module reset sets the module back to DHCP and clears the static addresses. The driver sends `ip_config` at each join: at the start, after `rejoin`, and after a reset in `run`. `C4` is always sent, because a rejected `C4` value turns DHCP off without an error.
* An address of 0.0.0.0 or 255.255.255.255 in `StaticIp` gives `Join(InvalidIpConfig)`. `run` sends nothing to the module. The module joins with `C4=0` and no `C6` and gives no error, but the address is 255.255.255.255. The module can also reject a value: `run` then returns `Join(InvalidIpConfig)`.
* `mac` and `network_info` work as soon as `run` has reset the module, also before the join. Before the first join, `network_info` shows 255.255.255.255 for all addresses and `joined` is `false`.
* With DHCP, `network_info` shows the addresses and both DNS servers from the DHCP server. A static IP of 192.168.100.250 with the gateway as DNS joined, did a TCP echo, and answered pings. With a static IP and no second DNS server, 4 of 90 lookups failed with `DnsError` after 10 s, at random positions. The module sends one query per lookup and does not send it again, so one lost reply fails the lookup. With `dns2: None` the module also sends the query to 0.0.0.0, which does not answer. Set `dns2` to a second server (0 of 60 lookups failed with 8.8.8.8), or do the lookup again in the app. `mac` gave the same address as the ARP table of the peer.
* A DNS lookup (`D0`) waits at most 10 s in total. It sends one query to each DNS server and does not send it again. The module holds 2 DNS servers (firmware source, not checked on the board).
* After `disconnect`, `network_info` shows 0.0.0.0 for the address, mask and gateway, and `joined` is `false`. After `rejoin`, the static address is back.
* The module keeps its static address while the MCU is halted. Make sure that no other device uses the address.
* The reply of `C?` holds the Wi-Fi password in plain text, and it crosses the SPI bus. The driver drops it, never logs it, and clears its reply buffer (best effort). The driver logs only the two letters of a failed command.
* Not checked on the board: `CA` with a second DNS server (the example sends none), `network_info` before the join through the public API (the spike and the host tests cover it), and the log of a bus error.

## Write timeout and UTC time

Checked on the board (firmware C3.5.2.7):

* A write that the peer does not take returns `Timeout` about 0.2 s after the timeout (when it had sent no data; else `Ok(n)`). The connection is then dead: every later write returns `Timeout` in about 0.23 s, and `read` does not end (board). A dead peer (FIN or RST) is different: `S3` answers `-1` in 8 to 17 ms, the write returns `SocketClosed`, and `read` returns `Ok(0)` once the data is read (board). After a module reset: not checked (`SocketClosed` if the module answers `-1`). With a `PY` under about 20 ms, a dead peer still shows as `Timeout`. Drop the socket. The other commands still work.
* The module counts data as written when it takes it, not when the peer gets it. In a test the module reported 5011 bytes and the peer got 1012.
* `PY` is one value for the whole module, and it is also the connect timeout. The driver sends the socket value before a write that needs it, and 10 s before each connect. `S2`, the write timeout in the manual, has no effect on this firmware: the driver does not send it.
* `PY` does not bound UDP sends. TLS writes use the same path as TCP; a stalled TLS peer is not checked.
* A stalled write locks the adapter until it ends: other sockets wait.
* `utc_time` returns the UTC time from the internet. On the test network it was there right after the join. Before that, it returns `None`.
* Do not put `with_timeout` around a write: a dropped write future corrupts the next command.

## MQTT

The module behavior comes from a board spike (firmware C3.5.2.7, a Mosquitto broker), done with temporary code. The host tests cover the driver code. The driver code was checked on the board, with the open items in TODO.md (Not checked on the board).

* `mqtt_connect` takes about 3 s. It uses plain TCP: there is no TLS. It waits until `run` has joined the network.
* Do not call `utc_time` before `mqtt_connect`. After `utc_time` (`GT`), `mqtt_connect` hung at `P6=1` in 10 of 10 board runs (`network_info` then `utc_time` then connect worked in 1 of 3): the broker saw a TCP connect and no CONNECT. The call ends as `Timeout` after 10 s, with a reset. The cause is not known.
* The module has one MQTT client. A second `mqtt_connect`, while an `EsWifiMqtt` exists, returns `OpenError` at once after the adapter lock is free. After a drop, `mqtt_connect` waits until `run` has closed the old session.
* A publish has QoS 1 and no retain. The subscribe QoS is 0. The driver sends the topic (`PM=0`) only when it changes.
* `receive_into` asks the module once and takes about 0.13 s when there is no message. It returns one message for each call, in order, and no topic. An empty message is lost. A message of more than 1460 bytes can return `ReadError` (not seen on the board); 2000 bytes gave `Timeout` and a reset of the module. Set `message_size_limit` in the broker. Poll `receive_into` with a `Timer`.
* The module sends the keep-alive ping by itself. It does not reconnect.
* A wrong password, a stopped broker or a closed port make the module stop answering. `mqtt_connect` then returns `Timeout` after 10 s, and the driver resets the module and joins the network again. That ends all sockets.
* A broker restart hangs the module for all sockets until the next MQTT call. That call returns `Timeout` after 10 s, and the driver resets the module. Poll `receive_into`, so that the next call comes soon. Drop the session and call `mqtt_connect` again.
* Each TCP call that waits for the hung module takes about 60 s and then fails, and the reset comes after it. A bus `Timeout` on any command (the ready timeout, or 8 KB of dropped bytes) resets the module and joins again, and all sockets end. The 60 s is the ready timeout of the bus: set a shorter one with `Pins::with_ready_timeout`.
* **The recovery after a broker failure is not reliable.** In 1 of 3 board runs, the module answered a publish after a broker restart with an error after 1.7 s (`WriteError`), not with a hang. The driver then does not reset the module. The drop of the session hung, and the next `mqtt_connect` took 34 s. With a TCP loop at the same time, the TCP echo stopped for 60 to 76 s, the MQTT `Timeout` came after 69 s, and in 1 of 2 runs the driver did not recover in 150 s. A wrong password gave `ConnectError` after 12 s, with no reset, in 1 of 2 runs. Use MQTT with a broker that stays up. After an MQTT error, call `rejoin` to reset the module.
* The module does not see a broker restart: a publish still gives OK, a read gives an empty OK, and the module does not connect again by itself. Only a new `mqtt_connect` connects again (firmware source, not checked on the board). No command shows the MQTT state: `PM=2,7` shows a flag that a broker failure does not clear (firmware source).
* The module has no command that clears a subscribe topic, and an empty topic makes it subscribe to the topic `2`. The driver sends all 3 `PM=1` indexes. An unused index gets a copy of topic 0: the broker sees the same SUBSCRIBE again, and a message arrives once. With no topic, all 3 indexes get `"`: the broker sees SUBSCRIBEs to the topic `"`, and a message arrives when somebody publishes to that topic. Deny that topic in the broker ACL.
* A message of more than 1460 bytes (2000 on the board) makes the call time out, and the driver resets the module. Anybody who can publish to a subscribed topic can do that. Set `message_size_limit` in the broker.
* The module keeps the password in plain text, and the module command `PM` shows it. The driver never sends a bare `PM` and never logs the user name or the password. The driver clears its command string after the send (best effort: a copy made by a move usually stays, and a dropped future skips the clear). A login on a plain TCP port sends the password as plain text on the network.
* `connect`, `tls_connect` and `listen` return `OpenError` until `run` has closed a dropped socket.
* A session that hangs and is then dropped holds the adapter for about 10 s: `run` sends `P6=0` one time, then resets the module. An `ERROR` reply frees the session with no reset.
* Not supported: TLS, will, retain, QoS 1 or 2 for the subscribe, the topic of a received message, a clean session that is off, and a reconnect by the module.

## Server limits

Checked on the board with firmware C3.5.2.7:

* One server has one current client. Up to 6 other clients wait in a queue (`P8=6`, checked with 3; the firmware takes 0 to 16). `accept` closes the current client and gets the oldest waiting one (`P5=10`).
* `P7` (the request TCP loop) does not give more clients at the same time. `P5=1` and then `P7=1` before the first client stops the module until a reset. The driver does not use `P7`.
* To serve several clients at the same time, call `listen` on different ports. At most 3 servers (TCP listeners and bound UDP sockets together). The 4th `listen` or bind returns `OpenError` and sends no command. With 4 servers, `S3` times out on all server sockets (board). The 4th slot works as a TCP client.
* Two servers on the same port are not possible: the second `listen` returns `ListenError`.
* The stop of a server with a connected client takes about 0.5 s (board, 9 of 9), so the 10 s stop limit is enough.
* After 3 cycles of `listen`, `accept` and stop since the last module reset, `accept` never returns the client in the 4th cycle (board, 3 of 3 runs). See TODO.md.
* A `listen` or bind future that is dropped while its commands run, and a stop of a dropped server with no reply in 10 s, reset the module. All sockets end.

## TLS limits

Checked on the board (firmware C3.5.2.7):

* TLS 1.2 only, with CBC cipher suites.
* The server key must be ECDSA P-256 with SHA-256 signatures. RSA and P-384 servers fail.
* No SNI: a server that needs it rejects the handshake.
* No host name check: any server with a certificate from the CA passes. Use a private CA.
* `tls_connect_insecure` sends `P9=0`: any server passes, also one with a self-signed certificate. It needs no credentials. `P9=0` does not stay in the module (checked on the board): the next `tls_connect` verifies again.
* The server handshake must stay under about 1 KB: one leaf certificate, no chain.
* A closed port hangs the module: it gave no reply in 90 to 100 s, with `PY=10000`, `PY=3000`, `S2=3000` and `S2=5000` (board, 9 of 9). No setting limits it: for TLS the module ignores the `PY` timeout and never reads `S2`, and a RST from a closed port gives no error. The module fails only at its SYN retry limit, after about 190 to 215 s (firmware source). A server handshake of about 1 KB or more also hung. `tls_connect` returns `Timeout` after 10 s, and the driver resets the module and joins again. All sockets end.
* Certificate sets 0 to 2 are write-once (OTP): a slot that holds a file cannot be written again or erased with an AT command. The driver uses set 3, which can be written again. To clear sets 0 to 2, re-flash a complete factory firmware image of the module with the [Inventek firmware updater](https://www.st.com/resource/en/utilities/inventek_fw_updater.zip) (images: <http://www.inventeksys.com/iwin/firmware/>). An incremental OTA update does not clear them. This is from Inventek user reports and the firmware source, and is not checked on this board.
* `PE=3` shows the state of set 3: `0,0,0` means that the 3 files are there, `1,1,1` means empty. Set 3 stays after a module reset and after a power cycle (board, 3 of 3 each: `PE=3` gave `0,0,0`, and a verified TLS connect worked).
* The client identity must be RSA-2048 (`BEGIN RSA PRIVATE KEY`), because the module needs a CA, a client certificate and a client key together. The server does not have to check them.
* `set_tls_credentials` writes flash: call it only when the files change. An identical rewrite answers `Match`.
* The CA and the key have at most 1708 bytes, and the client certificate at most 1480 bytes. A PEM of 1842 bytes hangs the module.
* The module limits for set 3 are 0x700 (1792) bytes for the CA, 0x5C8 (1480) bytes for the certificate and 0x6B8 (1720) bytes for the key (firmware source, not checked on the board). The driver uses 1480 for the certificate. For the CA and the key, it keeps 1708, the largest size that worked on the board.
* The example's `tls/` files are dummies. `tls/client.key` is a public key that only satisfies the module; never use it for anything else. The dummy certificates are valid from 2026-12-07 to 2036-12-04. The module does not check the validity dates of the server certificate: an expired and a not-yet-valid server certificate both connected (board, C3.5.2.7). An expired CA was not tested.
* Because the dates are not checked, a server key that leaked stays valid. To revoke it, make a new CA and write it again.

## Custom Bus

* `Bus::reset` returns a `Result`, and `PinError` has a `Reset` variant: a failed reset or wakeup pin gives `Error::Bus`, not a panic. An own `Bus` implementation must change the signature, and an exhaustive `match` on `PinError` needs the new variant.
* An own `Bus` must override `Bus::is_timeout`, or no bus timeout resets the module (the default is `false`).
