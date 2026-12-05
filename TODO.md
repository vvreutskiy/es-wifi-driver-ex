# TODO

## Features

Missing compared with the ST `es_wifi.c` driver and the IWIN command reference. Ranked by value.
Not checked: reply formats, and which commands firmware C3.5.2.5 accepts.

1. TLS client: `PF`, `PG` for credentials, `P9` for the verification level.
2. Network info and MAC: `C?`, `Z5`.
3. Static IP and DNS: `C4`, `C6`–`C9`.
4. Scan and all security types: `F0`, `C3=0..4`. Today only `C3=4` is sent.
5. Send timeout: `S2=ms` before `S3`.

Lower value:
- Ping: `T0`–`T3`.
- Access point mode: `A0`–`A2`.
- Multi-client server: `P7`.
- MQTT: `PM`.
- Auto-connect and join retry: `CC`, `CB`.
- UTC time: `GT`.
- Over-the-air update.

## Issues

### Other issues
- With the 4 slots in use, TCP `connect` and `listen` wait for a slot for ever and keep the adapter lock (`SocketPool` never wakes the waiters, and `socket()` is awaited under the lock). Use `try_open` and return `OpenError`, as UDP does.
- A panic ends in a HardFault in `__aeabi_memclr8` after the panic message. Not investigated.
- The Wi-Fi join often failed 2 or 3 times before it worked. Each retry takes about 13 s. The read path fixes of 2026-12-06 (stuffing, ready pin wait) may have removed this: the last 4 board runs joined at the first try. Count the join failures over about 10 starts before you close this item.
- A read on a closed client returns `ReadError`, not `Ok(0)`.
- `parser::atoi_u8` overflows for values above 255 and panics in debug builds (used by `ip_addr` in the join and connect reply parsers).

### Verify on hardware
- UDP, not checked: datagrams of 1461 to 1471 bytes (`R1=1472` fails, `R1=1460` works), all 4 slots in use, a TCP listener and a UDP bound socket together, and what the open UDP sockets do after `rejoin` or a reset.
- UDP, not checked: two connected sockets with the same remote port. The module fails the second one and can block, so the driver refuses it (`ConnectError`).
- UDP: a `Control::Close` that is lost because the channel is full leaks the slot of a connected socket. `Drop` uses `try_send`.
- Not checked: the `D0` time when no DNS server answers, and a 64-character host name.
- `CS`, `CR` and `CD` work on the board (checked 2026-12-05): connected gives `true` and an RSSI of -62 dB, `CD` gives `Ok`, then `false` and `None`, and `rejoin` joins again.
- Not checked: `system_settings` (`Z?`) on the board while joined. Log it in the client example and compare it with the capture (the capture was made when the module was not joined).
- Not checked: the raw reply bytes, what `CD` does to open client sockets, and whether the module joins again by itself after `CD` (the `CC` auto-connect mode).

## Improvements

From the review of the Zephyr `eswifi` driver and ST `es_wifi.c` (2026-12-05), ranked:

- Flush on overflow. When the read buffer is full, `Pins::read` stops and leaves bytes in the module. They corrupt the next reply. Zephyr reads and discards them while READY is high. Also reset the module when it sends data without end (ST `es_wifi_io.c`).
- Check the link on a timer in `run`: call `link_up` every 30 s and `rejoin` when it returns false. Zephyr does this, but it stops polling after the first disconnect: do not copy that.
- Check the reply structure for read data. `command_ok` fails when the word `ERROR` is anywhere in the reply, so a data reply that contains it can fail by mistake.
- End of stream on read. After a module error on `R0` (reply `-1`), close the socket and return `Ok(0)`. This also fixes the "read on a closed client" issue.
- Reject a carriage return character in the SSID and the password in `join_wep`. It would inject a command. Zephyr has the same gap.

- Put TLS, UDP, scan, and ping behind Cargo features to save flash.
- Make `Bus::reset` return an error instead of a panic when a reset or wakeup pin fails.
