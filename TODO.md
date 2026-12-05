# TODO

## Features

Missing compared with the ST `es_wifi.c` driver and the IWIN command reference. Ranked by value.
Not checked: reply formats, and which commands firmware C3.5.2.5 accepts.

1. DNS lookup: `D0=host`. Today `P3` needs a raw IP.
2. UDP: send-to and receive-from (`P1`, `S3`, `R0`, then `P?` for the sender). Check the `P1` values in the manual first.
3. TLS client: `PF`, `PG` for credentials, `P9` for the verification level.
4. Network info and MAC: `C?`, `Z5`, `I?`.
5. Static IP and DNS: `C4`, `C6`–`C9`.
6. Scan and all security types: `F0`, `C3=0..4`. Today only `C3=4` is sent.
7. Send timeout: `S2=ms` before `S3`.

Lower value:
- Ping: `T0`–`T3`.
- Access point mode: `A0`–`A2`.
- Multi-client server: `P7`.
- MQTT: `PM`.
- Auto-connect and join retry: `CC`, `CB`.
- UTC time: `GT`.
- Over-the-air update.

## Issues

### Reconnect (fixed 2026-12-06)

The client example failed after 1 to 3 minutes of reconnects. There were 3 causes, all in the SPI read path:

- The module sends words of two NAK bytes (stuffing) while it has no data, and holds the ready pin high. `Pins::read` kept them as data (`ffe0eb3`).
- After a command the module needs some time to pull the ready pin low. The wait for high returned at once, so the read started too early and the replies shifted by one (`605b1e6`).
- The first connect ran before the join (`1f05875`).

Two soak runs of about 350 connect cycles each had no error. Before, a run failed after 54 to 213 cycles.
Repeat the soak after a change to `src/bus.rs`: run the client example for 7 minutes against an echo server.

### Other issues
- A panic ends in a HardFault in `__aeabi_memclr8` after the panic message. Not investigated.
- The Wi-Fi join often failed 2 or 3 times before it worked. Each retry takes about 13 s. The read path fixes above may have removed this: the last 4 board runs joined at the first try. Count the join failures over about 10 starts before you close this item.
- A read on a closed client returns `ReadError`, not `Ok(0)`.

### Verify on hardware
- `CS`, `CR` and `CD` work on the board (checked 2026-12-05): connected gives `true` and an RSSI of -62 dB, `CD` gives `Ok`, then `false` and `None`, and `rejoin` joins again.
- Not checked: the raw reply bytes, what `CD` does to open client sockets, and whether the module joins again by itself after `CD` (the `CC` auto-connect mode).

## Improvements

From the review of the Zephyr `eswifi` driver and ST `es_wifi.c` (2026-12-05), ranked:

- Flush on overflow. When the read buffer is full, `Pins::read` stops and leaves bytes in the module. They corrupt the next reply. Zephyr reads and discards them while READY is high. Also reset the module when it sends data without end (ST `es_wifi_io.c`).
- Check the link on a timer in `run`: call `link_up` every 30 s and `rejoin` when it returns false. Zephyr does this, but it stops polling after the first disconnect: do not copy that.
- Check the reply structure for read data. `command_ok` fails when the word `ERROR` is anywhere in the reply, so a data reply that contains it can fail by mistake.
- End of stream on read. After a module error on `R0` (reply `-1`), close the socket and return `Ok(0)`. This also fixes the "read on a closed client" issue.
- Reject a carriage return character in the SSID and the password in `join_wep`. It would inject a command. Zephyr has the same gap.

- Put TLS, UDP, scan, and ping behind Cargo features to save flash.
- Implement `embedded_nal_async::Dns` (`D0`; reverse lookup returns an error) and `UdpStack` (`ConnectedUdp`, `UnconnectedUdp`). Both traits exist in `embedded-nal-async` 0.9.
- Make `Bus::reset` return an error instead of a panic when a reset or wakeup pin fails.
