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

### Reconnect

The client example fails after about 1 minute of reconnects.

**Status:** open. Found on 2026-12-05. Not caused by the `write_words` change.

#### Symptom
The client example `examples/stm32l4-discovery-kit` connects, writes, reads, and drops the socket in a loop.
After 37 to 60 cycles (about 50 to 60 s) it panics with one of these errors:

| Commit | Error | Panic line |
|---|---|---|
| `8092acf` | `WriteError` after about 37 cycles (49 s) | `main.rs:75` (`write`) |
| `cd647d1` | `ConnectError` after about 60 s | `main.rs:74` (`connect`) |

#### What works
One open connection with 420 write/read cycles over 110 s ran without errors.
So the SPI write path and long-running reads and writes are stable.
The fault is in the repeated connect and close sequence.

#### Test setup
- Board: B-L475E-IOT01A, Wi-Fi `mgts219`.
- Echo server: `/tmp/srv/echo.py` (asyncio, port 8088) on `opi5` (192.168.100.102).
- Command: `cargo run --release` in `examples/stm32l4-discovery-kit` with a `.env` file.

#### Ideas to check first
1. Log the first AT command that fails in `connect` and `write`. Compare it with the `P?` socket status.
2. Check if the module runs out of sockets. `Drop` sends `Control::Close` and the module may close the socket late.
3. Check if `SocketPool` and the module slot state differ after many open and close cycles.
4. Check the `Control::Close` path with a pause (for example 2 s) between cycles. Find the cycle time when the failure goes away.
5. Check the module free memory. The ST code may show a limit on the socket close rate.

### Other issues
- A panic ends in a HardFault in `__aeabi_memclr8` after the panic message. Not investigated.
- The Wi-Fi join often fails 2 or 3 times before it works. Each retry takes about 13 s.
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
- Edge before write (ST `SPI_WIFI_SendData`): check that READY went low after the command, then wait for high. Speculative: reads work on the board today.
- Reject a carriage return character in the SSID and the password in `join_wep`. It would inject a command. Zephyr has the same gap.

- Put TLS, UDP, scan, and ping behind Cargo features to save flash.
- Implement `embedded_nal_async::Dns` (`D0`; reverse lookup returns an error) and `UdpStack` (`ConnectedUdp`, `UnconnectedUdp`). Both traits exist in `embedded-nal-async` 0.9.
- Make `Bus::reset` return an error instead of a panic when a reset or wakeup pin fails.
